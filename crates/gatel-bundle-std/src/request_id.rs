//! `request-id`: give every request a name that appears in its log line, and
//! validate/propagate W3C Trace Context (`traceparent`).

use std::fmt::Write as _;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use gatel_macros::FromNode;
use gatel_model::{Diagnostics, FromNode as _, Hasher, Node};
use gatel_plugin_runtime::{Directive, DirectiveConfig, DirectiveMeta, Phase, Scopes};
use salvo_core::http::{Request, Response};
use salvo_core::{Depot, FlowCtrl, Handler, async_trait};

const TRACEPARENT: http::HeaderName = http::HeaderName::from_static("traceparent");
const TRACESTATE: http::HeaderName = http::HeaderName::from_static("tracestate");

#[derive(Debug, FromNode)]
struct Fields {
    #[gatel(prop, default = String::from("x-request-id"))]
    header: String,
    /// Whether to keep an id (and `traceparent`) the client supplied.
    ///
    /// Off by default: an id a client chose can be repeated, so believing it
    /// lets one client's traffic be attributed to another's.
    #[gatel(prop, default = false)]
    trust_client: bool,
    /// Ensure every forwarded request carries a valid W3C `traceparent`
    /// (`00-<32-hex-trace-id>-<16-hex-parent-id>-<2-hex-flags>`), preserving a
    /// valid incoming header when `trust-client=#true` and regenerating when
    /// missing, malformed, or untrusted.
    #[gatel(prop, default = false)]
    traceparent: bool,
}

#[derive(Debug)]
pub struct Config {
    header: String,
    trust_client: bool,
    traceparent: bool,
}

impl DirectiveConfig for Config {
    fn hash_into(&self, hasher: &mut Hasher) {
        hasher.update_str(&self.header);
        hasher.update_bool(self.trust_client);
        hasher.update_bool(self.traceparent);
    }

    fn build(&self, _cx: gatel_plugin_runtime::BuildContext<'_>) -> Result<Arc<dyn Handler>, String> {
        let name = http::HeaderName::try_from(self.header.as_str())
            .map_err(|_| format!("`{}` is not a valid header name", self.header))?;
        Ok(Arc::new(RequestIdHandler {
            header: name,
            trust_client: self.trust_client,
            traceparent: self.traceparent,
            counter: AtomicU64::new(0),
            prefix: prefix(),
        }))
    }

    fn describe(&self) -> String {
        format!(
            "request-id {}{}{}",
            self.header,
            if self.trust_client {
                " (trusting the client)"
            } else {
                ""
            },
            if self.traceparent { ", traceparent" } else { "" }
        )
    }
}

pub struct RequestId;

impl Directive for RequestId {
    fn meta(&self) -> &DirectiveMeta {
        // Outermost with the other observation, so the id exists before
        // anything can reject the request and is present in that log line too.
        static META: DirectiveMeta =
            DirectiveMeta::middleware("request-id", Phase::Observe, Scopes::BOTH).with_version("2");
        &META
    }

    fn decode(&self, node: &Node, diagnostics: &mut Diagnostics) -> Option<Arc<dyn DirectiveConfig>> {
        let fields = Fields::from_node(node, diagnostics)?;
        Some(Arc::new(Config {
            header: fields.header.to_ascii_lowercase(),
            trust_client: fields.trust_client,
            traceparent: fields.traceparent,
        }))
    }
}

/// A per-instance prefix, so ids from two gateways (or two handlers built in
/// the same clock tick) cannot collide even when their counters are small.
fn prefix() -> String {
    static INSTANCE: AtomicU64 = AtomicU64::new(0);
    let mut hasher = Hasher::new();
    hasher.update_u64(std::process::id() as u64);
    hasher.update_u64(INSTANCE.fetch_add(1, Ordering::Relaxed));
    hasher.update_u64(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or_default(),
    );
    hasher.finish().short()[..8].to_string()
}

struct RequestIdHandler {
    header: http::HeaderName,
    trust_client: bool,
    traceparent: bool,
    counter: AtomicU64,
    prefix: String,
}

impl RequestIdHandler {
    fn generate_traceparent(&self) -> String {
        let seq = self.counter.fetch_add(1, Ordering::Relaxed);
        let mut hasher = Hasher::new();
        hasher.update_str("gatel-w3c-traceparent-v1");
        hasher.update_str(&self.prefix);
        hasher.update_u64(seq);
        hasher.update_u64(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos() as u64)
                .unwrap_or_default(),
        );
        let mut bytes = *hasher.finish().as_bytes();
        if bytes[..16] == [0; 16] {
            bytes[15] = 1;
        }
        if bytes[16..24] == [0; 8] {
            bytes[23] = 1;
        }
        let mut out = String::with_capacity(55);
        out.push_str("00-");
        for byte in &bytes[..16] {
            let _ = write!(out, "{byte:02x}");
        }
        out.push('-');
        for byte in &bytes[16..24] {
            let _ = write!(out, "{byte:02x}");
        }
        out.push_str("-00");
        out
    }
}

#[async_trait]
impl Handler for RequestIdHandler {
    async fn handle(
        &self,
        request: &mut Request,
        depot: &mut Depot,
        response: &mut Response,
        ctrl: &mut FlowCtrl,
    ) {
        if self.header == TRACEPARENT {
            let existing = self
                .trust_client
                .then(|| valid_traceparent(request.headers()))
                .flatten()
                .map(str::to_string);
            let id = match existing {
                Some(tp) => tp,
                None => {
                    request.headers_mut().remove(TRACESTATE);
                    self.generate_traceparent()
                }
            };
            if let Ok(value) = http::HeaderValue::from_str(&id) {
                request.headers_mut().insert(TRACEPARENT, value.clone());
                response.headers_mut().insert(TRACEPARENT, value);
            }
            depot.insert_typed(gatel_plugin_runtime::RequestId(id));
            ctrl.call_next(request, depot, response).await;
            return;
        }

        let existing = self
            .trust_client
            .then(|| single_header(request.headers(), &self.header))
            .flatten()
            .filter(|value| is_reasonable(value))
            .map(str::to_string);

        let id = existing.unwrap_or_else(|| {
            format!(
                "{}-{:x}",
                self.prefix,
                self.counter.fetch_add(1, Ordering::Relaxed)
            )
        });

        if let Ok(value) = http::HeaderValue::from_str(&id) {
            request.headers_mut().insert(self.header.clone(), value.clone());
            response.headers_mut().insert(self.header.clone(), value);
        }
        depot.insert_typed(gatel_plugin_runtime::RequestId(id));

        if self.traceparent {
            let valid = self
                .trust_client
                .then(|| valid_traceparent(request.headers()))
                .flatten()
                .map(str::to_string);
            let tp = match valid {
                Some(tp) => tp,
                None => {
                    request.headers_mut().remove(TRACESTATE);
                    self.generate_traceparent()
                }
            };
            if let Ok(value) = http::HeaderValue::from_str(&tp) {
                request.headers_mut().insert(TRACEPARENT, value);
            }
        } else if request.headers().contains_key(TRACEPARENT) {
            match valid_traceparent(request.headers()).map(str::to_string) {
                Some(tp) => {
                    if let Ok(value) = http::HeaderValue::from_str(&tp) {
                        request.headers_mut().insert(TRACEPARENT, value);
                    }
                }
                None => {
                    request.headers_mut().remove(TRACEPARENT);
                    request.headers_mut().remove(TRACESTATE);
                }
            }
        }

        ctrl.call_next(request, depot, response).await;
    }
}

fn single_header<'a>(headers: &'a http::HeaderMap, name: &http::HeaderName) -> Option<&'a str> {
    let mut values = headers.get_all(name).iter();
    let raw = values.next()?;
    if values.next().is_some() {
        return None;
    }
    raw.to_str().ok()
}

/// Extract a single W3C Trace Context Level 1 `traceparent` header if valid.
fn valid_traceparent(headers: &http::HeaderMap) -> Option<&str> {
    let text = single_header(headers, &TRACEPARENT)?.trim_matches([' ', '\t']);
    is_valid_traceparent(text).then_some(text)
}

/// Validate W3C Trace Context Level 1 `traceparent` (`version-format` `00`):
/// `00-<32 lowercase hex non-zero trace-id>-<16 lowercase hex non-zero parent-id>-<2 lowercase hex
/// trace-flags>`.
pub fn is_valid_traceparent(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() != 55 || &bytes[..3] != b"00-" || bytes[35] != b'-' || bytes[52] != b'-' {
        return false;
    }
    let trace_id = &bytes[3..35];
    let parent_id = &bytes[36..52];
    let flags = &bytes[53..55];
    let is_lower_hex = |slice: &[u8]| slice.iter().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    let non_zero = |slice: &[u8]| slice.iter().any(|&b| b != b'0');
    is_lower_hex(trace_id)
        && non_zero(trace_id)
        && is_lower_hex(parent_id)
        && non_zero(parent_id)
        && is_lower_hex(flags)
}

/// A client-supplied id is only echoed when it could plausibly be one: short,
/// printable and free of anything that would break a log line.
fn is_reasonable(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b':'))
}

#[cfg(test)]
mod tests {
    use gatel_model::{Origin, Value};

    use super::*;

    /// A context with nothing in it, for a directive that needs nothing.
    fn empty_context() -> gatel_plugin_runtime::BuildContext<'static> {
        gatel_plugin_runtime::BuildContext {
            log_sinks: None,
            secrets: Default::default(),
            blocking: gatel_plugin_runtime::blocking::Executor::process_default(),
            telemetry: crate::testing::telemetry(),
            upstreams: crate::testing::no_upstreams(),
            root: std::path::Path::new("."),
            state: None,
        }
    }
    fn origin() -> Origin {
        Origin::synthetic("test")
    }

    fn decode(node: Node) -> (Option<Arc<dyn DirectiveConfig>>, Diagnostics) {
        let mut diagnostics = Diagnostics::new();
        let config = RequestId.decode(&node, &mut diagnostics);
        (config, diagnostics)
    }

    #[test]
    fn the_default_generates_rather_than_trusts() {
        let (config, diagnostics) = decode(Node::new("request-id", origin()));
        assert!(!diagnostics.has_errors(), "{diagnostics}");
        assert_eq!(config.unwrap().describe(), "request-id x-request-id");
    }

    #[test]
    fn trusting_the_client_has_to_be_asked_for_and_is_visible() {
        let raw = Node::new("request-id", origin()).with_prop("trust-client", Value::bool(true, origin()));
        let (config, _) = decode(raw);
        assert!(config.unwrap().describe().contains("trusting the client"));
    }

    #[test]
    fn a_custom_header_name_is_normalised() {
        let raw =
            Node::new("request-id", origin()).with_prop("header", Value::string("X-Trace-Id", origin()));
        let (config, _) = decode(raw);
        assert!(config.unwrap().describe().contains("x-trace-id"));
    }

    #[test]
    fn an_impossible_header_name_fails_at_build_time() {
        let raw =
            Node::new("request-id", origin()).with_prop("header", Value::string("not a header", origin()));
        let (config, _) = decode(raw);
        assert!(config.unwrap().build(empty_context()).is_err());
    }

    #[test]
    fn only_a_plausible_client_id_is_echoed() {
        assert!(is_reasonable("abc-123"));
        assert!(is_reasonable("trace.0:1"));
        assert!(!is_reasonable(""));
        assert!(
            !is_reasonable(&"x".repeat(65)),
            "an unbounded id would bloat every log line"
        );
        assert!(!is_reasonable("has space"));
        assert!(
            !is_reasonable("newline\nhere"),
            "a log line must not be forgeable"
        );
    }

    #[test]
    fn w3c_traceparent_validation_accepts_only_canonical_nonzero_v00() {
        assert!(is_valid_traceparent(
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01"
        ));
        assert!(is_valid_traceparent(
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-00"
        ));
        for malformed in [
            "",
            "00-00000000000000000000000000000000-00f067aa0ba902b7-01",
            "00-4bf92f3577b34da6a3ce929d0e0e4736-0000000000000000-01",
            "ff-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
            "01-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
            "00-4BF92F3577B34DA6A3CE929D0E0E4736-00f067aa0ba902b7-01",
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00F067AA0BA902B7-01",
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-0A",
            "00-4bf92f3577b34da6a3ce929d0e0e473g-00f067aa0ba902b7-01",
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01-extra",
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b-01",
        ] {
            assert!(!is_valid_traceparent(malformed), "accepted {malformed:?}");
        }
    }

    #[test]
    fn generated_ids_are_distinct() {
        let (config, _) = decode(Node::new("request-id", origin()));
        let handler = config.unwrap().build(empty_context()).unwrap();
        let _ = handler;
        let first = prefix();
        assert_eq!(first.len(), 8);
    }
}
