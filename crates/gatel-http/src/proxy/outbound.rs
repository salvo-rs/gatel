//! Building the request that goes out, and writing the answer that comes back.
//!
//! Filter hop-by-hop fields in both directions. Rebuild client forwarding
//! headers from trusted connection information.

use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use gatel_plan::UpstreamProtocol;
use gatel_state::{Body, BoxError, Endpoint, InFlight, Lease};
use http_body_util::{BodyExt, Full};
use salvo_core::http::{Request, Response};

use super::sanitize::{
    CLIENT_FORWARDING, HOP_BY_HOP, IngressSanitized, SanitizedRequestBody, is_forbidden_trailer_field,
    unprotected_connection_tokens,
};
use super::{Payload, ProxyError, ProxyTerminal};

/// Validate and extract the canonical authority (`host[:port]` or `[ipv6][:port]`)
/// shared by routing and upstream forwarding.
///
/// Rejects multiple `Host` header fields, userinfo (`@`), malformed `Host`
/// values, and requests whose URI authority disagrees with `Host`.
pub(crate) fn validate_request_authority(
    uri: &http::Uri,
    headers: &http::HeaderMap,
) -> Result<Option<http::uri::Authority>, &'static str> {
    let mut hosts = headers.get_all(http::header::HOST).iter();
    let host_raw = match (hosts.next(), hosts.next()) {
        (None, _) => None,
        (Some(_), Some(_)) => return Err("multiple Host headers"),
        (Some(raw), None) => Some(raw.to_str().map_err(|_| "invalid Host header")?.trim()),
    };

    if let Some(uri_auth) = uri.authority() {
        if uri_auth.as_str().contains('@') {
            return Err("userinfo is not allowed in authority");
        }
        if let Some(host_text) = host_raw
            && !uri_auth.as_str().eq_ignore_ascii_case(host_text)
        {
            return Err("conflicting URI authority and Host header");
        }
        return Ok(Some(uri_auth.clone()));
    }

    let Some(host_text) = host_raw.filter(|text| !text.is_empty()) else {
        return Ok(None);
    };
    let parsed = host_text
        .parse::<http::uri::Authority>()
        .map_err(|_| "invalid Host header")?;
    if parsed.as_str().contains('@') {
        return Err("userinfo is not allowed in Host");
    }
    Ok(Some(parsed))
}

/// Per-request authority validation result cached once before routing.
#[derive(Clone, Debug)]
pub(crate) struct ValidatedAuthority(pub Result<Option<http::uri::Authority>, &'static str>);

impl ValidatedAuthority {
    pub fn host_str(&self) -> Result<&str, &'static str> {
        self.0.as_ref().map_err(|error| *error).map(|authority| {
            authority
                .as_ref()
                .map_or("", |a| a.host().trim_start_matches('[').trim_end_matches(']'))
        })
    }
}

/// Extract the validated authority (`host[:port]` or `[ipv6][:port]`) the client asked for.
pub(super) fn client_authority(request: &Request) -> Option<http::uri::Authority> {
    if let Some(cached) = request.extensions().get::<ValidatedAuthority>() {
        return cached.0.as_ref().ok().and_then(Clone::clone);
    }
    validate_request_authority(request.uri(), request.headers())
        .ok()
        .flatten()
}

fn fallback_authority(spec: &gatel_plan::Upstream, endpoint: &Endpoint) -> String {
    if let Some(tls) = &spec.tls {
        return tls.server_name.clone();
    }
    if endpoint.target.unix_path().is_some() {
        return "localhost".to_string();
    }
    endpoint.target.describe()
}

fn replay_with_trailers(bytes: Bytes, fields: &http::HeaderMap, request_headers: &http::HeaderMap) -> Body {
    let mut trailers = fields.clone();
    trailers.retain(|name, _| !is_forbidden_trailer_field(name) && !request_headers.contains_key(name));
    let full = Full::new(bytes).map_err(|never| -> BoxError { match never {} });
    if trailers.is_empty() {
        full.boxed()
    } else {
        full.with_trailers(std::future::ready(Some(Ok(trailers)))).boxed()
    }
}

#[cfg(test)]
#[tokio::test]
async fn replay_keeps_request_trailers_on_every_attempt() {
    const DIGEST: &str = "sha-256=:X48E9qOokqqrvdts8nOJRJN3OWDUoyWxBf7kbu9DBPE=:";
    let mut fields = http::HeaderMap::new();
    fields.insert("x-checksum", http::HeaderValue::from_static("ok"));
    fields.insert("content-digest", http::HeaderValue::from_static(DIGEST));
    fields.insert("repr-digest", http::HeaderValue::from_static(DIGEST));
    fields.insert("content-type", http::HeaderValue::from_static("text/plain"));
    fields.insert("content-length", http::HeaderValue::from_static("4"));
    fields.insert("connection", http::HeaderValue::from_static("close"));
    fields.insert("authorization", http::HeaderValue::from_static("Bearer spoof"));
    fields.insert("x-forwarded-for", http::HeaderValue::from_static("1.2.3.4"));
    fields.insert("x-auth-user", http::HeaderValue::from_static("root"));
    let request_headers = http::HeaderMap::new();
    for _ in 0..2 {
        let mut body = replay_with_trailers(Bytes::from_static(b"test"), &fields, &request_headers);
        assert_eq!(body.frame().await.unwrap().unwrap().data_ref().unwrap(), "test");
        let end = body.frame().await.unwrap().unwrap().into_trailers().unwrap();
        assert_eq!(end["x-checksum"], "ok");
        assert_eq!(end["content-digest"], DIGEST);
        assert_eq!(end["repr-digest"], DIGEST);
        assert_eq!(end.len(), 3);
        assert!(body.frame().await.is_none());
    }

    // Colliding with an existing request header still strips the trailer field.
    let mut colliding_head = http::HeaderMap::new();
    colliding_head.insert("content-digest", http::HeaderValue::from_static(DIGEST));
    let mut body = replay_with_trailers(Bytes::from_static(b"test"), &fields, &colliding_head);
    assert_eq!(body.frame().await.unwrap().unwrap().data_ref().unwrap(), "test");
    let end = body.frame().await.unwrap().unwrap().into_trailers().unwrap();
    assert!(!end.contains_key("content-digest"));
    assert_eq!(end["repr-digest"], DIGEST);
    assert_eq!(end["x-checksum"], "ok");
    assert_eq!(end.len(), 2);
}

impl ProxyTerminal {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn build_request(
        &self,
        request: &mut Request,
        target: &str,
        authority: &str,
        endpoint: &Endpoint,
        client_ip: Option<std::net::IpAddr>,
        tls: bool,
        upgrade_to: Option<&str>,
        payload: &Payload,
    ) -> Result<http::Request<Body>, ProxyError> {
        let protocol = self.upstream.spec.protocol;
        let fallback;
        let effective_authority = if authority.is_empty() {
            fallback = fallback_authority(&self.upstream.spec, endpoint);
            &fallback
        } else {
            authority
        };

        let mut builder = match protocol {
            UpstreamProtocol::Http1 => http::Request::builder()
                .method(request.method().clone())
                .uri(target),
            UpstreamProtocol::Http2 => {
                let scheme = if self.upstream.spec.tls.is_some() {
                    "https"
                } else {
                    "http"
                };
                let uri = format!("{scheme}://{effective_authority}{target}")
                    .parse::<http::Uri>()
                    .map_err(|_| {
                        ProxyError::Upstream("the request authority or path is not a valid HTTP/2 URI".into())
                    })?;
                http::Request::builder()
                    .version(http::Version::HTTP_2)
                    .method(request.method().clone())
                    .uri(uri)
            }
        };

        let headers = builder.headers_mut().expect("a fresh builder has no error");
        // Rebuild the header map rather than editing it, so a hop-by-hop
        // header cannot survive by being spelled unusually.
        let ingress_sanitized = request.extensions().get::<IngressSanitized>().is_some();
        let connection_tokens = connection_tokens(request);
        let mut preserve_te_trailers = false;
        for (name, value) in request.headers() {
            // HeaderName already stores its normalized lowercase spelling.
            let lower = name.as_str();
            if lower == "te"
                && protocol == UpstreamProtocol::Http2
                && value.to_str().ok().is_some_and(|text| {
                    text.split(',')
                        .any(|token| token.trim().eq_ignore_ascii_case("trailers"))
                })
            {
                preserve_te_trailers = true;
                continue;
            }
            let untrusted_x_forwarded = !ingress_sanitized && lower.starts_with("x-forwarded-");
            if lower == "host"
                || HOP_BY_HOP.contains(&lower)
                || CLIENT_FORWARDING.contains(&lower)
                || untrusted_x_forwarded
                || connection_tokens.iter().any(|token| token == lower)
            {
                continue;
            }
            headers.append(name.clone(), value.clone());
        }
        if preserve_te_trailers {
            headers.insert(http::header::TE, http::HeaderValue::from_static("trailers"));
        }
        if protocol == UpstreamProtocol::Http1 {
            headers.insert(
                http::header::HOST,
                http::HeaderValue::from_str(effective_authority).map_err(|_| {
                    ProxyError::Upstream("the request host is not a valid header value".into())
                })?,
            );
        }
        // Forwarding headers are rewritten rather than appended to: the
        // dispatcher already decided which address is believable, and passing
        // an untrusted chain along would let a client choose its own identity
        // at the next hop.
        if let Some(ip) = client_ip
            && let Ok(value) = http::HeaderValue::from_maybe_shared(Bytes::from(ip.to_string()))
        {
            headers.insert("x-forwarded-for", value);
        }
        if !authority.is_empty()
            && let Ok(value) = http::HeaderValue::from_str(authority)
        {
            headers.insert("x-forwarded-host", value);
        }
        headers.insert(
            "x-forwarded-proto",
            http::HeaderValue::from_static(if tls { "https" } else { "http" }),
        );
        // `Connection` and `Upgrade` are hop-by-hop and were stripped above.
        // For an upgrade they are the point of the request, so they go back —
        // narrowed to exactly the protocol that was asked for.
        if let Some(protocol) = upgrade_to
            && let Ok(value) = http::HeaderValue::from_str(protocol)
        {
            headers.insert(http::header::UPGRADE, value);
            headers.insert(
                http::header::CONNECTION,
                http::HeaderValue::from_static("upgrade"),
            );
        }

        // Whatever this attempt is allowed to send. A buffered body is cloned
        // rather than moved, because the next attempt may need it too.
        let body = match payload {
            Payload::Empty => Full::new(Bytes::new()).map_err(|never| match never {}).boxed(),
            Payload::Buffered(bytes, trailers) => {
                if protocol == UpstreamProtocol::Http2
                    && let Some(trailers) = trailers
                {
                    replay_with_trailers(bytes.clone(), trailers, headers)
                } else {
                    Full::new(bytes.clone()).map_err(|never| match never {}).boxed()
                }
            }
            Payload::Streaming => {
                let header_keys = headers.keys().cloned().collect();
                SanitizedRequestBody {
                    inner: request.take_body(),
                    header_keys,
                }
                .boxed()
            }
        };
        builder
            .body(body)
            .map_err(|error| ProxyError::Upstream(error.to_string()))
    }

    /// Hand the backend's answer to the client.
    ///
    /// `lease` is consumed rather than dropped by the caller, and that is the
    /// whole point: the body below is still being read off that connection,
    /// so the connection is not idle and must not go back into the pool until
    /// the body says it is finished.
    pub(super) fn write_response(
        &self,
        response: &mut Response,
        upstream: http::Response<hyper::body::Incoming>,
        in_flight: InFlight,
        lease: Lease,
        deadline: tokio::time::Instant,
        overall: Duration,
    ) {
        use http_body::Body as _;

        let (parts, body) = upstream.into_parts();
        response.status_code(parts.status);
        forward_response_headers(parts.headers, response.headers_mut());
        if body.is_end_stream() {
            // Trailers-only (gRPC) or empty responses are already complete on
            // the wire: return the lease and in-flight slot immediately without
            // allocating body timers.
            return;
        }
        // Both guards ride along with the body, so they are released when the
        // response finishes or is dropped rather than when this function
        // returns: the in-flight count, and the connection itself.
        let gap = self.upstream.spec.timeouts.body_idle;
        let guarded = GuardedBody {
            inner: body,
            idle: tokio::time::sleep(gap),
            idle_armed: false,
            overall_sleep: tokio::time::sleep_until(deadline),
            gap,
            overall,
            _guard: in_flight,
            lease,
        };
        response.replace_body(salvo_core::http::ResBody::Boxed(Box::pin(guarded)));
    }
}

pub(super) fn forward_response_headers(mut headers: http::HeaderMap, dest: &mut http::HeaderMap) {
    let connection_tokens = unprotected_connection_tokens(&headers);
    headers.retain(|name, _| {
        let lower = name.as_str();
        !HOP_BY_HOP.contains(&lower) && !connection_tokens.iter().any(|token| token == lower)
    });
    if dest.is_empty() {
        // Hyper has already allocated and populated this map.
        *dest = headers;
    } else {
        // Preserve middleware values, including earlier Set-Cookie fields.
        for (name, value) in &headers {
            dest.append(name.clone(), value.clone());
        }
    }
}

pub(super) fn cookie_value<'a>(request: &'a Request, name: &str) -> Option<&'a str> {
    let header = request.headers().get(http::header::COOKIE)?.to_str().ok()?;
    header.split(';').find_map(|pair| {
        let (key, value) = pair.split_once('=')?;
        (key.trim() == name).then_some(value.trim())
    })
}

pub(super) fn connection_tokens(request: &Request) -> Vec<String> {
    unprotected_connection_tokens(request.headers())
}

/// Whether the request carries a body the upstream would have to read.
pub(super) fn has_body(request: &Request) -> bool {
    use http_body::Body as _;
    if request.headers().contains_key(http::header::TRANSFER_ENCODING) {
        return true;
    }
    declared_length(request).map_or_else(|| !request.body().is_end_stream(), |length| length > 0)
}

/// How long the client said its body is, if it said.
///
/// `None` means unknown length, including HTTP/2 DATA without Content-Length,
/// or no body at all. The caller distinguishes these using [`has_body`]; an
/// unknown length cannot be checked against a replay buffer budget in advance.
pub(super) fn declared_length(request: &Request) -> Option<u64> {
    if request.headers().contains_key(http::header::TRANSFER_ENCODING) {
        return None;
    }
    request
        .headers()
        .get(http::header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
}

pin_project_lite::pin_project! {
    /// A response body that keeps an in-flight guard alive, and gives up on a
    /// backend that stops sending it.
    ///
    /// `response-head` says how long the answer may take to start. Nothing said
    /// how long it may take to continue, so a backend that sent a header and
    /// then stalled held a connection, a pool slot and an in-flight count for
    /// as long as it liked — bounded only by `overall`, which is measured in
    /// minutes because it has to cover a legitimately long download.
    ///
    /// It also owns the lease, which is what keeps the connection out of the
    /// pool while the body is still coming down it.
    struct GuardedBody {
        #[pin]
        inner: hyper::body::Incoming,
        #[pin]
        idle: tokio::time::Sleep,
        idle_armed: bool,
        #[pin]
        overall_sleep: tokio::time::Sleep,
        gap: Duration,
        overall: Duration,
        _guard: InFlight,
        // The connection this body is arriving on. Held until the body is
        // done, because a connection that is still delivering a response is
        // not idle — parking it here let the next request be handed a socket
        // that was mid-answer, and hyper cancelled one of the two.
        lease: Lease,
    }
}

impl http_body::Body for GuardedBody {
    type Data = Bytes;
    type Error = BoxError;

    fn poll_frame(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Option<Result<http_body::Frame<Self::Data>, Self::Error>>> {
        let mut this = self.project();
        if this.overall_sleep.poll(context).is_ready() {
            this.lease.poison();
            return Poll::Ready(Some(Err(Box::new(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!(
                    "the response body exceeded the overall timeout of {:?}",
                    this.overall
                ),
            )) as BoxError)));
        }
        loop {
            match this.inner.as_mut().poll_frame(context) {
                Poll::Ready(Some(Ok(frame))) => {
                    *this.idle_armed = false;
                    match frame.into_trailers() {
                        Ok(mut trailers) => {
                            trailers.retain(|name, _| !is_forbidden_trailer_field(name));
                            if trailers.is_empty() {
                                continue;
                            }
                            return Poll::Ready(Some(Ok(http_body::Frame::trailers(trailers))));
                        }
                        Err(frame) => return Poll::Ready(Some(Ok(frame))),
                    }
                }
                Poll::Ready(Some(Err(error))) => {
                    *this.idle_armed = false;
                    this.lease.poison();
                    return Poll::Ready(Some(Err(Box::new(error) as BoxError)));
                }
                Poll::Ready(None) => {
                    *this.idle_armed = false;
                    return Poll::Ready(None);
                }
                // Nothing arrived. The response head is already on its way to the
                // client, so there is no status left to change: the only thing this
                // can do is stop, which truncates the body and frees everything the
                // stalled backend was holding.
                Poll::Pending => {
                    if !*this.idle_armed {
                        let gap = *this.gap;
                        this.idle.as_mut().reset(tokio::time::Instant::now() + gap);
                        *this.idle_armed = true;
                    }
                    return match this.idle.as_mut().poll(context) {
                        Poll::Ready(()) => {
                            this.lease.poison();
                            Poll::Ready(Some(Err(Box::new(std::io::Error::new(
                                std::io::ErrorKind::TimedOut,
                                format!("the backend stopped sending the response body for {:?}", this.gap),
                            )) as BoxError)))
                        }
                        Poll::Pending => Poll::Pending,
                    };
                }
            }
        }
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> http_body::SizeHint {
        self.inner.size_hint()
    }
}
