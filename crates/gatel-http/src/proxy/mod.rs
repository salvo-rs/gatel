//! The reverse proxy terminal.
//!
//! This lives in the kernel rather than in a bundle because endpoint
//! selection, health, connection reuse and retry are one correctness chain: a
//! plugin that could replace any single link could also break the others.
//!
//! Three files: the attempt loop here, [`outbound`] for the request that goes
//! out and the answer that comes back, and [`tunnel`] for the point where a
//! connection stops being HTTP.
//!
//! # What may be tried again
//!
//! A retry is only ever safe because of something the proxy knows about *this*
//! attempt, so the rule is written in terms of when the failure happened
//! rather than what it was:
//!
//! - Anything that failed **before a byte was sent** — nothing healthy to pick, no connection to be had, a
//!   queue that timed out — may be tried on another endpoint whatever the method, because the backend has not
//!   seen the request. This is `retry mode="safe"`.
//! - Anything that failed **after the request was on the wire** may only be tried again if the request can be
//!   reproduced exactly, which means the body was buffered or there was none. This is `retry mode="replay"`,
//!   and it can duplicate a non-idempotent request, which is why the configuration refuses to enable it
//!   without an explicit buffer size.
//! - An upgrade is never retried. The client is committed to one connection from the moment it asks.
//!
//! And on top of all three, a budget: retries are capped as a share of the
//! upstream's live traffic, so a backend that starts failing everything cannot
//! have its remaining capacity doubled by the gateway trying to help.

mod outbound;
mod sanitize;
mod tunnel;

use std::sync::Arc;
use std::time::Duration;

use bytes::{Bytes, BytesMut};
use gatel_state::selector::select_available;
use gatel_state::{CheckoutError, RequestKey, UpstreamRuntime};
use http_body_util::BodyExt;
pub(crate) use outbound::{ValidatedAuthority, validate_request_authority};
use salvo_core::http::{Request, Response, StatusCode};
use salvo_core::{Depot, FlowCtrl, Handler, async_trait};
pub(crate) use sanitize::sanitize_ingress_headers;

use crate::upgrade;

/// A proxy terminal bound to one upstream's runtime.
pub struct ProxyTerminal {
    upstream: Arc<UpstreamRuntime>,
    metrics: Arc<gatel_observe::metrics::Upstream>,
}

impl std::fmt::Debug for ProxyTerminal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProxyTerminal")
            .field("upstream", &self.upstream.spec.id.name())
            .finish()
    }
}

impl ProxyTerminal {
    pub fn new(upstream: Arc<UpstreamRuntime>, metrics: Arc<gatel_observe::metrics::Upstream>) -> Self {
        Self { upstream, metrics }
    }

    /// Record one attempt. Every path out of the attempt loop passes through
    /// here, so the four counters add up to the attempts actually made.
    fn attempted(&self, outcome: gatel_observe::Attempt, since: tokio::time::Instant) {
        self.metrics.attempted(outcome, since.elapsed());
    }
}

/// What this request can send, once or more than once.
#[derive(Debug)]
pub(crate) enum Payload {
    /// Nothing to send, so every attempt sends the same thing: nothing.
    Empty,
    /// Held in memory because the configuration asked for replay and the body
    /// was small enough to fit the buffer it named.
    Buffered(Bytes, Option<Box<http::HeaderMap>>),
    /// Passed straight through. Reproducing it is impossible, so nothing that
    /// happens after it starts moving may be tried again.
    Streaming,
}

impl Payload {
    /// Whether a failure *after* the request was sent may be tried again.
    fn is_reproducible(&self) -> bool {
        !matches!(self, Payload::Streaming)
    }
}

/// Why a proxied request failed, mapped to what the client is told.
#[derive(Debug)]
enum ProxyError {
    ReplayFull,
    MissingContext,
    /// Nothing is healthy, so there is nowhere to send it.
    NoEndpoint,
    /// A connection could not be obtained.
    Checkout(CheckoutError),
    /// The upstream did not answer in time.
    Timeout(&'static str, Duration),
    /// The upstream answered badly, or not at all.
    Upstream(String),
    /// The client's own body could not be read.
    ClientBody(String),
    /// The request asked for a protocol upgrade or authentication scheme that
    /// cannot safely traverse a shared reverse proxy.
    RejectedRequest(&'static str, &'static str),
}

impl ProxyError {
    fn status(&self) -> StatusCode {
        match self {
            ProxyError::MissingContext => StatusCode::INTERNAL_SERVER_ERROR,
            ProxyError::ReplayFull | ProxyError::NoEndpoint => StatusCode::SERVICE_UNAVAILABLE,
            ProxyError::Checkout(CheckoutError::QueueFull { .. } | CheckoutError::QueueTimeout(_)) => {
                StatusCode::SERVICE_UNAVAILABLE
            }
            ProxyError::Checkout(_) => StatusCode::BAD_GATEWAY,
            ProxyError::Timeout(..) => StatusCode::GATEWAY_TIMEOUT,
            ProxyError::Upstream(_) => StatusCode::BAD_GATEWAY,
            // Not the backend's fault and not ours: the request never arrived
            // in full, so 400 rather than a gateway error.
            ProxyError::ClientBody(_) | ProxyError::RejectedRequest(..) => StatusCode::BAD_REQUEST,
        }
    }

    /// What the client sees. Never the upstream's address or error text: that
    /// belongs in the log, not in a response to whoever asked.
    fn public_message(&self) -> &'static str {
        match self {
            ProxyError::MissingContext => "500 internal server error\n",
            ProxyError::ReplayFull => "503 replay memory exhausted\n",
            ProxyError::NoEndpoint => "503 no healthy backend\n",
            ProxyError::Checkout(CheckoutError::QueueFull { .. } | CheckoutError::QueueTimeout(_)) => {
                "503 backend at capacity\n"
            }
            ProxyError::Checkout(_) => "502 could not reach the backend\n",
            ProxyError::Timeout(..) => "504 the backend did not answer in time\n",
            ProxyError::Upstream(_) => "502 the backend replied badly\n",
            ProxyError::ClientBody(_) => "400 the request body could not be read\n",
            ProxyError::RejectedRequest(public, _) => public,
        }
    }

    fn detail(&self) -> String {
        match self {
            ProxyError::MissingContext => "missing dispatcher context".to_string(),
            ProxyError::ReplayFull => "replay memory exhausted".to_string(),
            ProxyError::NoEndpoint => "no eligible endpoint".to_string(),
            ProxyError::Checkout(error) => error.summary(),
            ProxyError::Timeout(stage, after) => format!("{stage} exceeded {after:?}"),
            ProxyError::Upstream(message) | ProxyError::ClientBody(message) => message.clone(),
            ProxyError::RejectedRequest(_, detail) => (*detail).to_string(),
        }
    }
}

#[async_trait]
impl Handler for ProxyTerminal {
    async fn handle(
        &self,
        request: &mut Request,
        depot: &mut Depot,
        response: &mut Response,
        _ctrl: &mut FlowCtrl,
    ) {
        let started = std::time::Instant::now();
        match self.proxy(request, depot, response).await {
            Ok(attempts) => {
                depot.insert_typed(gatel_plugin_runtime::ResponseOrigin::Upstream { attempts });
            }
            Err(error) => {
                tracing::warn!(
                    target: "gatel::upstream",
                    event = "upstream_failed",
                    upstream = self.upstream.spec.id.name(),
                    status = error.status().as_u16(),
                    detail = error.detail(),
                    elapsed_ms = started.elapsed().as_millis() as u64,
                );
                // The gateway could not reach the backend, so this answer is
                // the gateway's own and an error page may replace it. A status
                // the backend itself returned is not marked.
                depot.insert_typed(gatel_plugin_runtime::ResponseOrigin::Gateway);
                if matches!(error, ProxyError::ReplayFull) && request.version() != http::Version::HTTP_2 {
                    response
                        .headers_mut()
                        .insert(http::header::CONNECTION, http::HeaderValue::from_static("close"));
                }
                response.status_code(error.status());
                let _ = response.write_body(error.public_message());
            }
        }
    }
}

impl ProxyTerminal {
    async fn proxy(
        &self,
        request: &mut Request,
        depot: &mut Depot,
        response: &mut Response,
    ) -> Result<u32, ProxyError> {
        let spec = &self.upstream.spec;
        let timeouts = &spec.timeouts;
        let deadline = tokio::time::Instant::now() + timeouts.overall;

        let context = gatel_plugin_runtime::RequestContext::get(depot).ok_or(ProxyError::MissingContext)?;
        let client_ip = context.client_ip;
        let tls = context.tls;
        let uri = request.uri().clone();
        let target = uri.path_and_query().map(|value| value.as_str()).unwrap_or("/");
        let authority = outbound::client_authority(request);

        if sanitize::has_connection_bound_auth(request.headers()) {
            return Err(ProxyError::RejectedRequest(
                "400 connection-bound authentication cannot be proxied\n",
                "refused connection-bound NTLM/Negotiate authentication header",
            ));
        }
        if upgrade::has_forbidden_upgrade(request.headers()) {
            return Err(ProxyError::RejectedRequest(
                "400 h2c upgrades are not supported\n",
                "refused h2c/h2c-prior upgrade offer",
            ));
        }
        let upgrade_to = upgrade::requested_protocol(request.headers());
        if upgrade_to.is_some() && spec.protocol == gatel_plan::UpstreamProtocol::Http2 {
            // An upgrade over HTTP/2 is extended CONNECT, which is a different
            // mechanism. Saying so beats sending a request the backend will
            // answer confusingly.
            return Err(ProxyError::Upstream(
                "the upstream speaks HTTP/2, which does not carry an upgrade".into(),
            ));
        }
        // Taken before the outbound request is built, because the outbound
        // request must not inherit the client's upgrade handle.
        let client_upgrade = upgrade_to
            .as_ref()
            .and(request.extensions_mut().remove::<hyper::upgrade::OnUpgrade>());

        // An upgrade commits the client to one connection, so it is never
        // retried and its body is never buffered.
        let retry = spec.retry.as_ref().filter(|_| upgrade_to.is_none());
        let payload = tokio::time::timeout_at(deadline, self.payload(request, retry, timeouts.body_idle))
            .await
            .map_err(|_| ProxyError::Timeout("overall", timeouts.overall))??;
        let attempts_allowed = retry.map(|retry| retry.attempts.max(1)).unwrap_or(1);
        let per_try = retry.map(|retry| retry.per_try);
        let may_replay = retry.is_some_and(|retry| retry.mode == gatel_plan::RetryMode::Replay)
            && payload.is_reproducible();

        // Copied out of the request rather than borrowed from it, because the
        // attempt loop needs the key on every pass and needs the request itself
        // mutably in between. Only the two hashing strategies pay for it.
        let hashed_header: Option<String> = match &spec.balance {
            gatel_plan::Balance::HeaderHash { header } => request
                .headers()
                .get(header.as_str())
                .and_then(|value| value.to_str().ok())
                .map(str::to_string),
            _ => None,
        };
        let hashed_cookie: Option<String> = match &spec.balance {
            gatel_plan::Balance::CookieHash { cookie } => {
                outbound::cookie_value(request, cookie).map(str::to_string)
            }
            _ => None,
        };
        let key = RequestKey {
            client_ip,
            uri: target,
            header: hashed_header.as_deref(),
            cookie: hashed_cookie.as_deref(),
        };

        let preferred = request
            .extensions()
            .get::<Arc<crate::request_budget::ProxyContext>>()
            .and_then(|ctx| ctx.preferred);
        let mut excluded: Vec<String> = Vec::new();
        let mut last: Option<ProxyError> = None;

        for attempt in 1..=attempts_allowed {
            // Every attempt after the first has to fit in the upstream's retry
            // budget. Held for the whole attempt, so what the budget measures
            // is retries actually in flight rather than retries begun.
            let _retry_permit = match attempt {
                1 => None,
                _ => match self.upstream.retry_budget.take(
                    self.upstream.endpoints.in_flight(),
                    retry.map(|retry| retry.budget_percent).unwrap_or(0),
                ) {
                    Some(permit) => Some(permit),
                    None => {
                        tracing::debug!(
                            target: "gatel::upstream",
                            event = "retry_budget_exhausted",
                            upstream = spec.id.name(),
                            attempt,
                        );
                        break;
                    }
                },
            };

            if attempt > 1 {
                self.metrics.retries.increment();
            }
            let attempt_started = tokio::time::Instant::now();
            // An attempt gets its own slice of the overall budget, so one slow
            // endpoint cannot spend the time the next attempt would have used.
            let attempt_deadline = match per_try {
                Some(per_try) => deadline.min(attempt_started + per_try),
                None => deadline,
            };
            let out_of_time = |elapsed: tokio::time::Instant| -> ProxyError {
                match (per_try, elapsed >= deadline) {
                    (Some(per_try), false) => ProxyError::Timeout("per-try", per_try),
                    _ => ProxyError::Timeout("overall", timeouts.overall),
                }
            };

            let Some(selection) = select_available(
                &spec.balance,
                self.upstream.endpoints.all(),
                &excluded,
                &self.upstream.selector,
                &key,
            ) else {
                self.attempted(gatel_observe::Attempt::Unavailable, attempt_started);
                return Err(last.unwrap_or(ProxyError::NoEndpoint));
            };
            let endpoint = selection.endpoint;
            // Held until the response body finishes, so `least-conn` counts
            // work rather than sockets.
            let in_flight = self.upstream.endpoints.claim(&endpoint);

            let checkout = tokio::time::timeout_at(
                attempt_deadline,
                self.upstream
                    .pool
                    .checkout_preferred(&endpoint, timeouts, Some(&self.metrics), preferred),
            )
            .await;

            let mut lease = match checkout {
                Ok(Ok(lease)) => lease,
                Ok(Err(error)) => {
                    // Every checkout failure happened before a byte was sent,
                    // so trying elsewhere cannot duplicate anything — whatever
                    // the method, and whether or not there is a body.
                    tracing::debug!(
                        target: "gatel::upstream",
                        event = "checkout_failed",
                        endpoint = %endpoint.id,
                        attempt,
                        detail = error.summary(),
                    );
                    // Local admission pressure is not evidence of backend failure.
                    match &error {
                        CheckoutError::QueueFull { .. } => self.metrics.queue_full.increment(),
                        CheckoutError::QueueTimeout(_) => self.metrics.queue_timeout.increment(),
                        CheckoutError::Draining => {}
                        _ => {
                            self.upstream.endpoints.report_traffic(&endpoint.id, true);
                        }
                    }
                    excluded.push(endpoint.id.clone());
                    // A connection that could not be made is a failure; a queue
                    // that was full is capacity. Telling them apart is the
                    // difference between fixing a backend and adding one.
                    self.attempted(
                        match error {
                            CheckoutError::Connect(_) => gatel_observe::Attempt::Failed,
                            _ => gatel_observe::Attempt::Unavailable,
                        },
                        attempt_started,
                    );
                    last = Some(ProxyError::Checkout(error));
                    continue;
                }
                Err(_) => {
                    self.attempted(gatel_observe::Attempt::TimedOut, attempt_started);
                    let now = tokio::time::Instant::now();
                    let error = out_of_time(now);
                    // Running out of the overall budget ends the request; using
                    // up one attempt's slice is what per-try is for, and the
                    // failure is still a pre-send one.
                    if now >= deadline {
                        return Err(error);
                    }
                    excluded.push(endpoint.id.clone());
                    last = Some(error);
                    continue;
                }
            };

            lease.observe(self.metrics.clone());
            let request_out = self.build_request(
                request,
                target,
                authority.as_ref().map_or("", |value| value.as_str()),
                &endpoint,
                client_ip,
                tls,
                upgrade_to.as_deref(),
                &payload,
            )?;
            let head_deadline = attempt_deadline.min(tokio::time::Instant::now() + timeouts.response_head);
            let sending = std::time::Instant::now();
            let sent = tokio::time::timeout_at(head_deadline, lease.send(request_out)).await;

            let upstream_response = match sent {
                Ok(Ok(upstream_response)) => {
                    self.metrics.head_time.record(sending.elapsed());
                    upstream_response
                }
                Ok(Err(error)) => {
                    // The request was already on the wire, so the upstream may
                    // have acted on it. Only a request that can be reproduced
                    // exactly, under a configuration that asked for replay, is
                    // sent again.
                    self.upstream.endpoints.report_traffic(&endpoint.id, true);
                    self.attempted(gatel_observe::Attempt::Failed, attempt_started);
                    lease.poison();
                    if !may_replay {
                        return Err(ProxyError::Upstream(error.to_string()));
                    }
                    excluded.push(endpoint.id.clone());
                    last = Some(ProxyError::Upstream(error.to_string()));
                    continue;
                }
                Err(_) => {
                    self.upstream.endpoints.report_traffic(&endpoint.id, true);
                    self.attempted(gatel_observe::Attempt::TimedOut, attempt_started);
                    lease.poison();
                    let now = tokio::time::Instant::now();
                    let error = if now >= head_deadline && head_deadline < attempt_deadline {
                        ProxyError::Timeout("response-head", timeouts.response_head)
                    } else {
                        out_of_time(now)
                    };
                    if !may_replay || now >= deadline {
                        return Err(error);
                    }
                    excluded.push(endpoint.id.clone());
                    last = Some(error);
                    continue;
                }
            };

            let status = upstream_response.status().as_u16();
            // Answered means the head came back, whatever it said: a 500 from a
            // backend that is reachable is a different problem from one that is
            // not, and the status class already carries the first.
            self.attempted(gatel_observe::Attempt::Answered, attempt_started);

            // A backend that agreed to upgrade means this connection stops
            // being HTTP. Verify the 101 actually honours the requested
            // protocol before leaving the pool and splicing a raw tunnel.
            if status == 101 {
                let Some(expected_protocol) = upgrade_to.as_deref() else {
                    self.upstream.endpoints.report_traffic(&endpoint.id, true);
                    lease.poison();
                    return Err(ProxyError::Upstream(
                        "upstream returned 101 Switching Protocols without an upgrade request".into(),
                    ));
                };
                if !upgrade::response_matches_protocol(upstream_response.headers(), expected_protocol) {
                    self.upstream.endpoints.report_traffic(&endpoint.id, true);
                    lease.poison();
                    return Err(ProxyError::Upstream(
                        "upstream 101 Switching Protocols did not match requested Upgrade protocol".into(),
                    ));
                }
                self.upstream.endpoints.report_traffic(&endpoint.id, false);
                lease.poison();
                self.start_tunnel(
                    response,
                    upstream_response,
                    client_upgrade,
                    in_flight,
                    &endpoint.id,
                    request
                        .extensions()
                        .get::<Arc<crate::request_budget::ProxyContext>>()
                        .map(|ctx| ctx.work.clone()),
                );
                return Ok(attempt);
            }

            let failed = self.upstream.endpoints.counts_as_failure(status);
            if self.upstream.endpoints.report_traffic(&endpoint.id, failed) {
                tracing::info!(
                    target: "gatel::upstream",
                    event = "endpoint_ejected",
                    upstream = self.upstream.spec.id.name(),
                    endpoint = %endpoint.id,
                    status,
                );
            }

            // The lease goes with the response: the body is still being read
            // off that connection, so it is not free until the body is done.
            self.write_response(
                response,
                upstream_response,
                in_flight,
                lease,
                deadline,
                timeouts.overall,
            );
            return Ok(attempt);
        }

        Err(last.unwrap_or(ProxyError::NoEndpoint))
    }

    /// Decide what this request is able to send, and how many times.
    ///
    /// Buffering is refused rather than attempted when the size is not
    /// declared. A chunked upload has no length to check against the budget the
    /// operator set, and reading it to find out would mean holding an unbounded
    /// amount of somebody else's data to answer a question about a limit.
    async fn payload(
        &self,
        request: &mut Request,
        retry: Option<&gatel_plan::Retry>,
        body_idle: Duration,
    ) -> Result<Payload, ProxyError> {
        let Some(length) = outbound::declared_length(request) else {
            return Ok(if outbound::has_body(request) {
                Payload::Streaming
            } else {
                Payload::Empty
            });
        };
        if length == 0 {
            use http_body::Body as _;
            // A zero-length H2 body can still carry trailers.
            if request.version() == http::Version::HTTP_2 && !request.body().is_end_stream() {
                return Ok(Payload::Streaming);
            }
            return Ok(Payload::Empty);
        }
        let Some(max_buffer) = retry.and_then(|retry| {
            (retry.mode == gatel_plan::RetryMode::Replay && length <= retry.buffer.bytes())
                .then_some(retry.buffer.bytes())
        }) else {
            return Ok(Payload::Streaming);
        };
        let mut buffered = crate::request_budget::Buffered(Bytes::new(), None);
        if let Some(ctx) = request
            .extensions()
            .get::<Arc<crate::request_budget::ProxyContext>>()
        {
            let Some(permit) = ctx.replay.reserve(length) else {
                ctx.listener.replay_rejected.increment();
                return Err(ProxyError::ReplayFull);
            };
            ctx.listener.replay_reserved.add(length as i64);
            buffered.1 = Some((permit, ctx.listener.clone()));
        }
        let mut body = request.take_body();
        let cap = usize::try_from(length.min(max_buffer)).unwrap_or(usize::MAX);
        let mut collected = BytesMut::with_capacity(cap.min(64 * 1024));
        let mut trailers = None;
        loop {
            let next = tokio::time::timeout(body_idle, body.frame())
                .await
                .map_err(|_| ProxyError::ClientBody(format!("client body stalled for {body_idle:?}")))?;
            let Some(frame) = next else {
                break;
            };
            let frame = frame.map_err(|error| ProxyError::ClientBody(error.to_string()))?;
            if let Some(data) = frame.data_ref() {
                if (collected.len() as u64).saturating_add(data.len() as u64) > length {
                    return Err(ProxyError::ClientBody(
                        "client sent more bytes than declared for replay buffer".into(),
                    ));
                }
                collected.extend_from_slice(data);
            } else if let Ok(fields) = frame.into_trailers() {
                trailers = Some(Box::new(fields));
            }
        }
        if collected.len() as u64 != length {
            return Err(ProxyError::ClientBody(
                "incomplete request body for replay".into(),
            ));
        }
        buffered.0 = collected.freeze();
        Ok(Payload::Buffered(Bytes::from_owner(buffered), trailers))
    }
}

#[cfg(test)]
mod tests;
