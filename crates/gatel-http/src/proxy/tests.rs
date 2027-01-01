//! What the proxy must keep true regardless of the backend.
//!
//! Everything here is about a decision the proxy makes on its own: what it
//! forwards, what it refuses to forward, what it tells the client when it
//! cannot reach anything, and which failures it is allowed to try again.

use salvo_core::http::header::HeaderValue;

use super::outbound::{connection_tokens, cookie_value, has_body};
use super::sanitize::{
    HOP_BY_HOP, has_connection_bound_auth, is_forbidden_trailer_field, sanitize_ingress_headers,
};
use super::*;

fn request_with(headers: &[(&str, &str)]) -> Request {
    let mut request = Request::default();
    for (name, value) in headers {
        request.headers_mut().append(
            http::HeaderName::from_bytes(name.as_bytes()).unwrap(),
            HeaderValue::from_str(value).unwrap(),
        );
    }
    request
}

#[test]
fn a_request_without_a_body_may_be_retried() {
    assert!(!has_body(&request_with(&[])));
    assert!(!has_body(&request_with(&[("content-length", "0")])));
    assert!(has_body(&request_with(&[("content-length", "12")])));
    assert!(has_body(&request_with(&[("transfer-encoding", "chunked")])));
}

#[test]
fn headers_named_by_connection_are_treated_as_hop_by_hop() {
    let request = request_with(&[("connection", "keep-alive, X-Custom-Hop"), ("x-custom-hop", "1")]);
    let tokens = connection_tokens(&request);
    assert!(tokens.contains(&"x-custom-hop".to_string()));
    assert!(HOP_BY_HOP.contains(&"keep-alive"));
    assert!(HOP_BY_HOP.contains(&"http2-settings"));
    assert!(connection_tokens(&request_with(&[("connection", "Keep-Alive")])).is_empty());
}

#[test]
fn protected_end_to_end_and_security_headers_cannot_be_stripped_by_connection() {
    let protected = [
        "authorization",
        "proxy-authorization",
        "cookie",
        "set-cookie",
        "origin",
        "host",
        "cache-control",
        "vary",
        "range",
        "if-match",
        "if-none-match",
        "if-modified-since",
        "if-unmodified-since",
        "if-range",
        "content-type",
        "content-length",
        "content-encoding",
        "content-digest",
        "content-security-policy",
        "content-security-policy-report-only",
        "forwarded",
        "x-forwarded-for",
        "x-forwarded-proto",
        "x-forwarded-user",
        "x-real-ip",
        "strict-transport-security",
        "x-frame-options",
        "x-content-type-options",
        "referrer-policy",
        "permissions-policy",
        "cross-origin-opener-policy",
        "cross-origin-embedder-policy",
        "cross-origin-resource-policy",
        "x-request-id",
        "traceparent",
        "tracestate",
    ];
    let nominated = format!("{}, x-custom-hop", protected.join(", "));
    let request = request_with(&[("connection", &nominated)]);
    assert_eq!(connection_tokens(&request), vec!["x-custom-hop".to_string()]);

    let mut src = http::HeaderMap::new();
    src.insert("connection", HeaderValue::from_str(&nominated).unwrap());
    src.insert(
        "content-security-policy",
        HeaderValue::from_static("default-src 'self'"),
    );
    src.insert("set-cookie", HeaderValue::from_static("sid=abc; Secure"));
    src.insert(
        "strict-transport-security",
        HeaderValue::from_static("max-age=63072000"),
    );
    src.insert("x-custom-hop", HeaderValue::from_static("dropped"));
    let mut dest = http::HeaderMap::new();
    outbound::forward_response_headers(src, &mut dest);
    assert_eq!(dest["content-security-policy"], "default-src 'self'");
    assert_eq!(dest["set-cookie"], "sid=abc; Secure");
    assert_eq!(dest["strict-transport-security"], "max-age=63072000");
    assert!(!dest.contains_key("x-custom-hop"));
}

#[test]
fn ingress_sanitization_strips_client_connection_targets_and_untrusted_x_forwarded() {
    let mut req = request_with(&[
        ("connection", "x-auth-user, authorization, TE, x-custom-hop"),
        ("authorization", "Bearer secret"),
        ("x-auth-user", "attacker"),
        ("x-custom-hop", "hop"),
        ("te", "gzip, trailers"),
        ("http2-settings", "AAMAAABkAAQCAAAAAAIAAAAA"),
        ("forwarded", "for=1.2.3.4"),
        ("x-real-ip", "1.2.3.4"),
        ("x-forwarded-for", "1.2.3.4"),
        ("x-forwarded-user", "root"),
        ("x-forwarded-prefix", "/admin"),
        ("x-forwarded-uri", "/internal"),
        ("x-forwarded-scheme", "https"),
        ("x-forwarded-ssl", "on"),
        ("x-forwarded-method", "DELETE"),
    ]);
    sanitize_ingress_headers(&mut req);
    assert_eq!(req.headers()["authorization"], "Bearer secret");
    assert_eq!(req.headers()["te"], "trailers");
    assert!(!req.headers().contains_key("connection"));
    assert!(!req.headers().contains_key("x-auth-user"));
    assert!(!req.headers().contains_key("x-custom-hop"));
    assert!(!req.headers().contains_key("http2-settings"));
    assert!(!req.headers().contains_key("forwarded"));
    assert!(!req.headers().contains_key("x-real-ip"));
    for name in req.headers().keys() {
        assert!(!name.as_str().starts_with("x-forwarded-"), "leaked {name}");
    }

    let mut ws = request_with(&[
        ("connection", "keep-alive, Upgrade, x-auth-user"),
        ("upgrade", "websocket"),
        ("x-auth-user", "attacker"),
    ]);
    sanitize_ingress_headers(&mut ws);
    assert_eq!(ws.headers()["connection"], "upgrade");
    assert_eq!(ws.headers()["upgrade"], "websocket");
    assert!(!ws.headers().contains_key("x-auth-user"));
}

#[test]
fn connection_bound_ntlm_and_negotiate_auth_are_detected() {
    for (header, value) in [
        ("authorization", "NTLM"),
        ("authorization", "NTLM TlRMTVNTUAABAAAA"),
        ("authorization", "  ntlm\tTlRMTVNTUAABAAAA"),
        ("authorization", "Negotiate"),
        ("authorization", "negotiate YIIFfQYGKwYBBQUCoIIFcTCCBW2g"),
        ("proxy-authorization", "NTLM TlRMTVNTUAABAAAA"),
        ("proxy-authorization", "Negotiate YIIFfQ=="),
    ] {
        let req = request_with(&[(header, value)]);
        assert!(has_connection_bound_auth(req.headers()), "{header}: {value}");
    }
    for (header, value) in [
        ("authorization", "Basic dXNlcjpwYXNz"),
        ("authorization", "Bearer eyJhbGciOiJIUzI1NiJ9"),
        ("authorization", "NTLMv2 custom"),
        ("authorization", "NegotiateToken abc"),
        ("proxy-authorization", "Basic dXNlcjpwYXNz"),
    ] {
        let req = request_with(&[(header, value)]);
        assert!(!has_connection_bound_auth(req.headers()), "{header}: {value}");
    }
}

#[test]
fn trailer_policy_blocks_framing_auth_and_forwarding_fields_while_allowing_metadata() {
    for forbidden in [
        "connection",
        "http2-settings",
        "transfer-encoding",
        "te",
        "trailer",
        "host",
        "content-length",
        "content-encoding",
        "content-type",
        "content-range",
        "content-disposition",
        "content-location",
        "content-language",
        "content-security-policy",
        "content-security-policy-report-only",
        "authorization",
        "proxy-authorization",
        "cookie",
        "set-cookie",
        "cache-control",
        "vary",
        "forwarded",
        "x-forwarded-for",
        "x-forwarded-user",
        "x-real-ip",
        "true-client-ip",
        "cf-connecting-ip",
        "x-auth-user",
        "remote-user",
    ] {
        let name = http::HeaderName::from_bytes(forbidden.as_bytes()).unwrap();
        assert!(is_forbidden_trailer_field(&name), "{forbidden}");
    }
    for allowed in [
        "content-digest",
        "repr-digest",
        "grpc-status",
        "grpc-message",
        "x-checksum",
        "server-timing",
    ] {
        let name = http::HeaderName::from_bytes(allowed.as_bytes()).unwrap();
        assert!(!is_forbidden_trailer_field(&name), "{allowed}");
    }
}

#[test]
fn forwarding_response_headers_filters_every_hop_and_preserves_cookie_order() {
    for prefilled in [false, true] {
        let mut src = http::HeaderMap::new();
        let mut dest = http::HeaderMap::new();
        if prefilled {
            dest.append("set-cookie", HeaderValue::from_static("local=1"));
            dest.insert("x-local", HeaderValue::from_static("kept"));
        }
        src.append("connection", HeaderValue::from_static("keep-alive, X-Hop"));
        src.append("connection", HeaderValue::from_static("x-Other"));
        for name in ["x-hop", "x-other", "keep-alive", "transfer-encoding", "upgrade"] {
            src.append(name, HeaderValue::from_static("one"));
            src.append(name, HeaderValue::from_static("two"));
        }
        src.append("set-cookie", HeaderValue::from_static("a=1"));
        src.append("set-cookie", HeaderValue::from_static("b=2"));
        src.insert("content-type", HeaderValue::from_static("text/plain"));
        outbound::forward_response_headers(src, &mut dest);
        assert_eq!(dest.len(), if prefilled { 5 } else { 3 });
        assert_eq!(dest["content-type"], "text/plain");
        let cookies: Vec<_> = dest.get_all("set-cookie").iter().collect();
        if prefilled {
            assert_eq!(dest["x-local"], "kept");
            assert_eq!(cookies, ["local=1", "a=1", "b=2"]);
        } else {
            assert_eq!(cookies, ["a=1", "b=2"]);
        }
    }
}

#[test]
fn cookies_are_found_among_others() {
    let request = request_with(&[("cookie", "a=1; session=abc; b=2")]);
    assert_eq!(cookie_value(&request, "session"), Some("abc"));
    assert_eq!(cookie_value(&request, "absent"), None);
}

#[test]
fn failures_never_leak_the_backend_into_the_response() {
    let error = ProxyError::Upstream("connection refused by 10.0.0.7:9000".into());
    assert!(!error.public_message().contains("10.0.0.7"));
    assert_eq!(error.status(), StatusCode::BAD_GATEWAY);
    // The detail is still available for the log.
    assert!(error.detail().contains("10.0.0.7"));
}

#[test]
fn capacity_problems_are_not_reported_as_bad_gateway() {
    let full = ProxyError::Checkout(CheckoutError::QueueFull { waiting: 9, limit: 8 });
    assert_eq!(full.status(), StatusCode::SERVICE_UNAVAILABLE);
    let refused = ProxyError::Checkout(CheckoutError::Connect("refused".into()));
    assert_eq!(refused.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(
        ProxyError::Timeout("response-head", Duration::from_secs(1)).status(),
        StatusCode::GATEWAY_TIMEOUT
    );
}
