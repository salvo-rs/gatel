//! Handing a connection over once both ends agreed to stop speaking HTTP.
//!
//! A 101 is where the proxy stops being a proxy. The connection leaves the
//! pool — it can never carry another request — and both halves are spliced
//! together for as long as the upgrade timeouts allow.

use salvo_core::http::{Response, StatusCode};

use super::ProxyTerminal;
use super::sanitize::{HOP_BY_HOP, unprotected_connection_tokens};
use crate::upgrade;

impl ProxyTerminal {
    /// Answer the client with the backend's 101 and hand both halves to the
    /// tunnel once hyper has switched the connection.
    pub(super) fn start_tunnel(
        &self,
        response: &mut Response,
        upstream_response: http::Response<hyper::body::Incoming>,
        client_upgrade: Option<hyper::upgrade::OnUpgrade>,
        in_flight: gatel_state::InFlight,
        endpoint: &str,
        work: Option<crate::connection_work::ConnectionWork>,
    ) {
        let Some(work) = work else {
            response.status_code(StatusCode::BAD_GATEWAY);
            return;
        };
        let (parts, _) = upstream_response.into_parts();
        let mut extensions = parts.extensions;
        let Some(backend_upgrade) = extensions.remove::<hyper::upgrade::OnUpgrade>() else {
            tracing::warn!(
                target: "gatel::upstream",
                event = "upstream_upgrade_unavailable",
                upstream = self.upstream.spec.id.name(),
                endpoint,
            );
            response.status_code(StatusCode::BAD_GATEWAY);
            return;
        };
        let Some(client_upgrade) = client_upgrade else {
            tracing::warn!(
                target: "gatel::connection",
                event = "client_upgrade_unavailable",
                detail = "the client connection cannot be upgraded",
            );
            response.status_code(StatusCode::BAD_GATEWAY);
            return;
        };

        response.status_code(StatusCode::SWITCHING_PROTOCOLS);
        response.headers_mut().insert(
            http::header::CONNECTION,
            http::HeaderValue::from_static("Upgrade"),
        );
        if let Some(value) = parts.headers.get(http::header::UPGRADE) {
            response
                .headers_mut()
                .insert(http::header::UPGRADE, value.clone());
        }
        let connection_tokens = unprotected_connection_tokens(&parts.headers);
        for (name, value) in &parts.headers {
            let lower = name.as_str();
            if HOP_BY_HOP.contains(&lower) || connection_tokens.iter().any(|token| token == lower) {
                continue;
            }
            response.headers_mut().append(name.clone(), value.clone());
        }

        let timeouts = self.upstream.spec.timeouts;
        let upstream = self.upstream.spec.id.name().to_string();
        let endpoint = endpoint.to_string();
        let registered = work.set(async move {
            // Both futures resolve only after the 101 has actually been sent,
            // which is why this waits rather than upgrading in place.
            let (client, backend) = match tokio::time::timeout(timeouts.response_head, async {
                tokio::try_join!(client_upgrade, backend_upgrade)
            })
            .await
            {
                Ok(Ok(pair)) => pair,
                failure => {
                    tracing::debug!(
                        target: "gatel::connection",
                        event = "upgrade_failed",
                        timed_out = failure.is_err(),
                    );
                    return;
                }
            };
            let reason = upgrade::tunnel(
                client,
                backend,
                timeouts.upgrade_idle,
                timeouts.upgrade_duration,
                in_flight,
            )
            .await;
            tracing::debug!(
                target: "gatel::connection",
                event = "tunnel_closed",
                upstream,
                endpoint,
                reason = reason.as_str(),
            );
        });
        if registered.is_err() {
            response.status_code(StatusCode::BAD_GATEWAY);
        }
    }
}
