//! Request ingress, header hop-by-hop, connection-bound auth, and HTTP trailer
//! sanitization rules for the reverse proxy.

use std::pin::Pin;
use std::task::{Context, Poll};

use bytes::Bytes;
use gatel_state::BoxError;
use salvo_core::http::Request;

/// Headers that describe one hop and must never be forwarded to the next one.
pub(super) const HOP_BY_HOP: [&str; 10] = [
    "connection",
    "http2-settings",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "proxy-connection",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
];

/// Client-supplied forwarding claims that must never pass through untouched.
pub(super) const CLIENT_FORWARDING: [&str; 6] = [
    "forwarded",
    "x-forwarded-for",
    "x-forwarded-host",
    "x-forwarded-port",
    "x-forwarded-proto",
    "x-real-ip",
];

/// Marker recorded once `Dispatcher` has stripped untrusted client hop-by-hop
/// and `x-forwarded-*` headers at request ingress, before route guards or
/// `headers` directives execute.
#[derive(Clone, Copy, Debug)]
pub(crate) struct IngressSanitized;

/// End-to-end framing, routing, caching, authentication, and security headers
/// that a `Connection` header token must never be allowed to strip on either
/// the request or response path.
pub(crate) fn is_protected_connection_target(lower: &str) -> bool {
    if lower.starts_with("content-") || lower.starts_with("x-forwarded-") {
        return true;
    }
    matches!(
        lower,
        "authorization"
            | "proxy-authorization"
            | "cookie"
            | "set-cookie"
            | "origin"
            | "host"
            | "cache-control"
            | "pragma"
            | "expires"
            | "age"
            | "etag"
            | "last-modified"
            | "location"
            | "www-authenticate"
            | "vary"
            | "range"
            | "if-match"
            | "if-none-match"
            | "if-modified-since"
            | "if-unmodified-since"
            | "if-range"
            | "forwarded"
            | "x-real-ip"
            | "true-client-ip"
            | "cf-connecting-ip"
            | "strict-transport-security"
            | "x-frame-options"
            | "x-content-type-options"
            | "referrer-policy"
            | "permissions-policy"
            | "cross-origin-opener-policy"
            | "cross-origin-embedder-policy"
            | "cross-origin-resource-policy"
            | "clear-site-data"
            | "x-request-id"
            | "traceparent"
            | "tracestate"
    )
}

/// Extract custom hop-by-hop header names nominated by `Connection`, excluding
/// standard `HOP_BY_HOP` entries and protected end-to-end/security headers.
pub(super) fn unprotected_connection_tokens(headers: &http::HeaderMap) -> Vec<String> {
    headers
        .get_all(http::header::CONNECTION)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(',').map(str::trim))
        // Already stripped unconditionally. The usual keep-alive header
        // requires no allocation.
        .filter(|token| !token.is_empty() && !token.eq_ignore_ascii_case("keep-alive"))
        .map(str::to_ascii_lowercase)
        .filter(|token| !HOP_BY_HOP.contains(&token.as_str()) && !is_protected_connection_target(token))
        .collect()
}

/// Strip client `Connection`-nominated non-protected hop-by-hop headers and
/// untrusted `forwarded` / `x-real-ip` / `x-forwarded-*` claims at request
/// ingress before `Phase::Guard` (`forward-auth`, etc.) and `headers` run.
///
/// Preserves normalized `Connection: upgrade` + `Upgrade` when an upgrade was
/// offered, and preserves `TE: trailers` when `trailers` was offered.
pub(crate) fn sanitize_ingress_headers(request: &mut Request) {
    if request.extensions().get::<IngressSanitized>().is_some() {
        return;
    }
    {
        let mut headers = request.headers_mut();
        let mut has_upgrade_token = false;
        let mut nominated: Vec<http::HeaderName> = Vec::new();
        for value in headers.get_all(http::header::CONNECTION) {
            let Ok(text) = value.to_str() else {
                continue;
            };
            for raw in text.split(',') {
                let token = raw.trim();
                if token.is_empty() {
                    continue;
                }
                if token.eq_ignore_ascii_case("upgrade") {
                    has_upgrade_token = true;
                    continue;
                }
                if token.eq_ignore_ascii_case("te") || token.eq_ignore_ascii_case("keep-alive") {
                    continue;
                }
                if let Ok(name) = http::HeaderName::from_bytes(token.as_bytes())
                    && !is_protected_connection_target(name.as_str())
                {
                    nominated.push(name);
                }
            }
        }

        let preserve_te_trailers = headers
            .get_all(http::header::TE)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .flat_map(|value| value.split(','))
            .any(|token| token.trim().eq_ignore_ascii_case("trailers"));
        let preserve_upgrade = has_upgrade_token && headers.contains_key(http::header::UPGRADE);

        for name in nominated {
            headers.remove(name);
        }
        headers.remove(http::header::CONNECTION);
        headers.remove("keep-alive");
        headers.remove("http2-settings");
        headers.remove("proxy-connection");
        headers.remove(http::header::TE);
        if preserve_te_trailers {
            headers.insert(http::header::TE, http::HeaderValue::from_static("trailers"));
        }
        if preserve_upgrade {
            headers.insert(
                http::header::CONNECTION,
                http::HeaderValue::from_static("upgrade"),
            );
        } else {
            headers.remove(http::header::UPGRADE);
        }

        headers.retain(|name, _| {
            let lower = name.as_str();
            lower != "forwarded" && lower != "x-real-ip" && !lower.starts_with("x-forwarded-")
        });
    }

    request.extensions_mut().insert(IngressSanitized);
}

/// Detect connection-bound authentication schemes (`NTLM` or `Negotiate`) that
/// must never be multiplexed over a shared upstream keep-alive connection pool.
pub(super) fn has_connection_bound_auth(headers: &http::HeaderMap) -> bool {
    for header_name in [http::header::AUTHORIZATION, http::header::PROXY_AUTHORIZATION] {
        for value in headers.get_all(header_name) {
            let scheme = value
                .as_bytes()
                .trim_ascii_start()
                .split(|byte| byte.is_ascii_whitespace())
                .next()
                .unwrap_or_default();
            if scheme.eq_ignore_ascii_case(b"NTLM") || scheme.eq_ignore_ascii_case(b"Negotiate") {
                return true;
            }
        }
    }
    false
}

/// Returns `true` when `name` is prohibited in HTTP trailers per RFC 9110 §6.5.1
/// or could smuggle authentication, routing, caching, or proxy metadata.
///
/// Permits RFC 9530 integrity trailers such as `content-digest` and `repr-digest`
/// while blocking framing, representation, and security `content-*` fields.
pub(super) fn is_forbidden_trailer_field(name: &http::HeaderName) -> bool {
    let lower = name.as_str();
    if HOP_BY_HOP.contains(&lower)
        || lower.starts_with(':')
        || lower.starts_with("x-forwarded-")
        || lower.starts_with("x-auth-")
    {
        return true;
    }
    matches!(
        lower,
        "host"
            | "content-length"
            | "content-encoding"
            | "content-type"
            | "content-range"
            | "content-disposition"
            | "content-location"
            | "content-language"
            | "content-security-policy"
            | "content-security-policy-report-only"
            | "authorization"
            | "www-authenticate"
            | "authentication-info"
            | "proxy-authentication-info"
            | "cookie"
            | "set-cookie"
            | "cache-control"
            | "pragma"
            | "expires"
            | "age"
            | "date"
            | "location"
            | "retry-after"
            | "vary"
            | "warning"
            | "clear-site-data"
            | "expect"
            | "max-forwards"
            | "range"
            | "if-match"
            | "if-none-match"
            | "if-modified-since"
            | "if-unmodified-since"
            | "if-range"
            | "forwarded"
            | "x-real-ip"
            | "true-client-ip"
            | "cf-connecting-ip"
            | "x-remote-user"
            | "remote-user"
            | "origin"
            | "alt-svc"
            | "strict-transport-security"
            | "x-frame-options"
            | "x-content-type-options"
            | "referrer-policy"
            | "permissions-policy"
            | "cross-origin-opener-policy"
            | "cross-origin-embedder-policy"
            | "cross-origin-resource-policy"
            | "x-request-id"
            | "traceparent"
            | "tracestate"
    )
}

pin_project_lite::pin_project! {
    /// Sanitizes trailing `HEADERS` frames on streaming request bodies so
    /// forbidden RFC 9110 §6.5.1 fields, hop-by-hop/forwarding metadata, and
    /// headers already present in the request head cannot be smuggled in trailers.
    pub(super) struct SanitizedRequestBody<B> {
        #[pin]
        pub(super) inner: B,
        pub(super) header_keys: Vec<http::HeaderName>,
    }
}

impl<B> http_body::Body for SanitizedRequestBody<B>
where
    B: http_body::Body<Data = Bytes>,
    B::Error: Into<BoxError>,
{
    type Data = Bytes;
    type Error = BoxError;

    fn poll_frame(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Option<Result<http_body::Frame<Self::Data>, Self::Error>>> {
        let mut this = self.project();
        loop {
            match this.inner.as_mut().poll_frame(context) {
                Poll::Ready(Some(Ok(frame))) => match frame.into_trailers() {
                    Ok(mut trailers) => {
                        trailers.retain(|name, _| {
                            !is_forbidden_trailer_field(name)
                                && !this.header_keys.iter().any(|existing| existing == name)
                        });
                        if trailers.is_empty() {
                            continue;
                        }
                        return Poll::Ready(Some(Ok(http_body::Frame::trailers(trailers))));
                    }
                    Err(frame) => return Poll::Ready(Some(Ok(frame))),
                },
                Poll::Ready(Some(Err(error))) => return Poll::Ready(Some(Err(error.into()))),
                Poll::Ready(None) => return Poll::Ready(None),
                Poll::Pending => return Poll::Pending,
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
