use std::collections::VecDeque;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use gatel_model::{Hasher, Snapshot, SourceId, SourceSnapshot};
use gatel_plan::Outcome;
use http_body::Frame;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use super::*;
use crate::admin::AdminApi;
use crate::admin::server::AdminServer;
use crate::admin::tests::{TOKEN, setup};

const READ_TOKEN: &str = "fedcba9876543210fedcba9876543210";

struct NeverRead;
impl Body for NeverRead {
    type Data = Bytes;
    type Error = Infallible;
    fn poll_frame(
        self: Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        panic!("rejected request or GET must not read body")
    }
}

struct Frames(VecDeque<Frame<Bytes>>);
impl Body for Frames {
    type Data = Bytes;
    type Error = Infallible;
    fn poll_frame(
        mut self: Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        std::task::Poll::Ready(self.0.pop_front().map(Ok))
    }
}

struct Backend {
    address: SocketAddr,
    handle: tokio::task::JoinHandle<()>,
}

impl Drop for Backend {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

async fn spawn_backend(label: &'static str) -> Backend {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(async move {
                loop {
                    let mut head = Vec::new();
                    while !head.ends_with(b"\r\n\r\n") {
                        let Ok(byte) = socket.read_u8().await else {
                            return;
                        };
                        head.push(byte);
                        if head.len() > 8192 {
                            return;
                        }
                    }
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\n\r\n{label}",
                        label.len()
                    );
                    if socket.write_all(response.as_bytes()).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    Backend { address, handle }
}

async fn raw_http(address: SocketAddr, raw: &str) -> (u16, String) {
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut socket = TcpStream::connect(address).await.unwrap();
        socket.write_all(raw.as_bytes()).await.unwrap();
        let mut bytes = Vec::new();
        socket.read_to_end(&mut bytes).await.unwrap();
        let text = String::from_utf8(bytes).unwrap();
        let (head, body) = text.split_once("\r\n\r\n").unwrap();
        let status: u16 = head
            .lines()
            .next()
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse()
            .unwrap();
        (status, body.to_owned())
    })
    .await
    .unwrap()
}

async fn admin_get(address: SocketAddr, token: &str, path: &str) -> (u16, serde_json::Value) {
    let (status, body) = raw_http(
        address,
        &format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {token}\r\n\r\n"),
    )
    .await;
    let json = serde_json::from_str(&body).unwrap_or(serde_json::Value::String(body));
    (status, json)
}

async fn admin_post_json(
    address: SocketAddr,
    token: &str,
    path: &str,
    payload: &str,
) -> (u16, serde_json::Value) {
    let (status, body) = raw_http(
        address,
        &format!(
            "POST {path} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\n\r\n{payload}",
            payload.len()
        ),
    )
    .await;
    let json = serde_json::from_str(&body).unwrap_or(serde_json::Value::String(body));
    (status, json)
}

async fn proxy_get(address: SocketAddr, path: &str) -> (u16, String) {
    raw_http(
        address,
        &format!("GET {path} HTTP/1.1\r\nHost: example.com\r\nConnection: close\r\n\r\n"),
    )
    .await
}

#[tokio::test]
async fn guards_methods_media_types_limits_and_json_schema_are_enforced() {
    let (app, api) = setup().await;
    let api = api
        .with_read_token(Some(zeroize::Zeroizing::new(READ_TOKEN.into())))
        .unwrap();

    for (method, path, token, origin, content_type, expected, allow) in [
        ("GET", "/v1/upstreams", None, false, None, 401, None),
        ("POST", "/v1/upstreams/drain", None, false, None, 401, None),
        ("GET", "/v1/upstreams", Some(TOKEN), true, None, 403, None),
        ("POST", "/v1/upstreams/drain", Some(TOKEN), true, None, 403, None),
        (
            "POST",
            "/v1/upstreams/drain",
            Some(READ_TOKEN),
            false,
            Some("application/json"),
            403,
            None,
        ),
        (
            "POST",
            "/v1/upstreams/undrain",
            Some(READ_TOKEN),
            false,
            Some("application/json"),
            403,
            None,
        ),
        (
            "POST",
            "/v1/upstreams",
            Some(TOKEN),
            false,
            None,
            405,
            Some("GET"),
        ),
        (
            "OPTIONS",
            "/v1/upstreams",
            Some(TOKEN),
            false,
            None,
            405,
            Some("GET"),
        ),
        (
            "GET",
            "/v1/upstreams/drain",
            Some(TOKEN),
            false,
            None,
            405,
            Some("POST"),
        ),
        (
            "OPTIONS",
            "/v1/upstreams/drain",
            Some(TOKEN),
            false,
            None,
            405,
            Some("POST"),
        ),
        (
            "OPTIONS",
            "/v1/upstreams/undrain",
            Some(TOKEN),
            false,
            None,
            405,
            Some("POST"),
        ),
        ("POST", "/v1/upstreams/drain", Some(TOKEN), false, None, 415, None),
        (
            "POST",
            "/v1/upstreams/drain",
            Some(TOKEN),
            false,
            Some("application/kdl"),
            415,
            None,
        ),
        (
            "POST",
            "/v1/upstreams/drain",
            Some(TOKEN),
            false,
            Some("application/json; charset=latin1"),
            415,
            None,
        ),
    ] {
        let mut builder = Request::builder().method(method).uri(path);
        if let Some(token) = token {
            builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        if origin {
            builder = builder.header(header::ORIGIN, "https://evil.example");
        }
        if let Some(ct) = content_type {
            builder = builder.header(header::CONTENT_TYPE, ct);
        }
        let response = api.handle(builder.body(NeverRead).unwrap()).await;
        assert_eq!(
            response.status().as_u16(),
            expected,
            "{method} {path} expected {expected}"
        );
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        assert_eq!(response.headers()[header::CONNECTION], "close");
        if let Some(allow) = allow {
            assert_eq!(response.headers()[header::ALLOW], allow);
        }
    }

    // Content-Encoding and oversized Content-Length (> 16 KiB) fail before reading body.
    let encoded = Request::builder()
        .method("POST")
        .uri("/v1/upstreams/drain")
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::CONTENT_ENCODING, "gzip")
        .body(NeverRead)
        .unwrap();
    assert_eq!(
        api.handle(encoded).await.status(),
        StatusCode::UNSUPPORTED_MEDIA_TYPE
    );

    let oversized_cl = Request::builder()
        .method("POST")
        .uri("/v1/upstreams/drain")
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::CONTENT_LENGTH, (MAX_JSON_BODY + 1).to_string())
        .body(NeverRead)
        .unwrap();
    assert_eq!(
        api.handle(oversized_cl).await.status(),
        StatusCode::PAYLOAD_TOO_LARGE
    );

    // Exhausting write slots rejects drain mutations while read_token GET /v1/upstreams succeeds.
    let write_permits = api.requests.acquire_many(8).await.unwrap();
    let blocked_drain = Request::builder()
        .method("POST")
        .uri("/v1/upstreams/drain")
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(NeverRead)
        .unwrap();
    assert_eq!(
        api.handle(blocked_drain).await.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    let read_ok = Request::builder()
        .method("GET")
        .uri("/v1/upstreams")
        .header(header::AUTHORIZATION, format!("Bearer {READ_TOKEN}"))
        .body(NeverRead)
        .unwrap();
    assert_eq!(api.handle(read_ok).await.status(), StatusCode::OK);
    drop(write_permits);

    // Streaming body exceeding 16 KiB without Content-Length returns 413.
    let streaming_overflow = Frames(VecDeque::from([
        Frame::data(Bytes::from(vec![b' '; MAX_JSON_BODY])),
        Frame::data(Bytes::from_static(b" ")),
    ]));
    let overflow_req = Request::builder()
        .method("POST")
        .uri("/v1/upstreams/drain")
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(streaming_overflow)
        .unwrap();
    assert_eq!(
        api.handle(overflow_req).await.status(),
        StatusCode::PAYLOAD_TOO_LARGE
    );

    // Strict JSON schema checks (deny unknown/duplicate/empty/non-string fields).
    for bad_json in [
        "{",
        "[]",
        r#"{"upstream":"api"}"#,
        r#"{"endpoint":"a"}"#,
        r#"{"upstream":"","endpoint":"a"}"#,
        r#"{"upstream":"api","endpoint":""}"#,
        r#"{"upstream":1,"endpoint":"a"}"#,
        r#"{"upstream":"api","endpoint":"a","extra":true}"#,
        r#"{"upstream":"first","upstream":"api","endpoint":"a"}"#,
    ] {
        let request = Request::builder()
            .method("POST")
            .uri("/v1/upstreams/drain")
            .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Full::new(Bytes::copy_from_slice(bad_json.as_bytes())))
            .unwrap();
        assert_eq!(
            api.handle(request).await.status(),
            StatusCode::BAD_REQUEST,
            "expected 400 for payload: {bad_json}"
        );
    }

    app.shutdown().await;
}

#[tokio::test]
async fn end_to_end_admin_drain_preserves_across_probes_shifts_traffic_and_updates_readiness() {
    let backend_a = spawn_backend("alpha").await;
    let backend_b = spawn_backend("beta").await;
    let backend_static = spawn_backend("static-one").await;

    let gateway_socket = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let gateway_addr = gateway_socket.local_addr().unwrap();

    // Declare "zeta-static" before "api" in KDL to verify deterministic name sorting.
    let config = format!(
        r#"
global {{ http "{gateway_addr}" }}
upstream "zeta-static" {{
    endpoint "{}" id="s1" weight=2
}}
upstream "api" {{
    endpoint "{}" id="a"
    endpoint "{}" id="b"
    balance "round-robin"
    health "http" path="/healthz" interval="50ms" timeout="40ms" healthy-threshold=1 unhealthy-threshold=1
}}
site "*" {{
    route "/readyz" {{ health "ready" }}
    route "/*" {{ proxy upstream="api" }}
}}
"#,
        backend_static.address, backend_a.address, backend_b.address
    );

    let mut hash = Hasher::new();
    hash.update_str(&config);
    let snapshot = Snapshot::new()
        .with(
            SourceSnapshot::observe(
                SourceId::file("main"),
                hash.finish(),
                gatel_kdl::lower(&config, "admin-drain-e2e.kdl").unwrap(),
                None,
            )
            .unwrap(),
        )
        .with(SourceSnapshot::observe(SourceId::admin(), Hasher::new().finish(), vec![], None).unwrap());

    let app = Arc::new(App::from_snapshot(std::env::temp_dir(), snapshot).unwrap());
    app.binds.adopt(gateway_socket).unwrap();
    assert!(matches!(app.reload().await, Outcome::Started { .. }));

    let api = Arc::new(
        AdminApi::new(&app, zeroize::Zeroizing::new(TOKEN.into()))
            .unwrap()
            .with_read_token(Some(zeroize::Zeroizing::new(READ_TOKEN.into())))
            .unwrap(),
    );
    let admin = AdminServer::start(std::net::TcpListener::bind("127.0.0.1:0").unwrap(), api).unwrap();
    let admin_addr = admin.address();

    // Wait for active health probes on "api" to transition both endpoints to "healthy".
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let (status, body) = admin_get(admin_addr, READ_TOKEN, "/v1/upstreams").await;
            assert_eq!(status, 200);
            assert_eq!(body["schema_version"], 1);
            let list = body["upstreams"].as_array().unwrap();
            assert_eq!(list.len(), 2);
            assert_eq!(list[0]["name"], "api");
            assert_eq!(list[1]["name"], "zeta-static");
            let endpoints = list[0]["endpoints"].as_array().unwrap();
            if endpoints.iter().all(|ep| ep["health"] == "healthy") {
                assert!(
                    endpoints
                        .iter()
                        .all(|ep| ep["eligible"] == true && ep["ejected"] == false)
                );
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("active probes should mark both backends healthy");

    // Read token cannot invoke drain or undrain.
    let (status, _) = admin_post_json(
        admin_addr,
        READ_TOKEN,
        "/v1/upstreams/drain",
        r#"{"upstream":"api","endpoint":"a"}"#,
    )
    .await;
    assert_eq!(status, 403);

    // Before drain, traffic balances across alpha and beta.
    let mut initial = Vec::new();
    for _ in 0..4 {
        let (code, body) = proxy_get(gateway_addr, "/hello").await;
        assert_eq!(code, 200);
        initial.push(body);
    }
    assert_eq!(initial.iter().filter(|b| b.as_str() == "alpha").count(), 2);
    assert_eq!(initial.iter().filter(|b| b.as_str() == "beta").count(), 2);

    // Drain endpoint "a" with write token.
    let (status, drained) = admin_post_json(
        admin_addr,
        TOKEN,
        "/v1/upstreams/drain",
        r#"{"upstream":"api","endpoint":"a"}"#,
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(
        drained,
        serde_json::json!({
            "schema_version": 1,
            "upstream": "api",
            "endpoint": "a",
            "health": "draining",
            "changed": true,
            "in_flight": 0,
        })
    );

    // Across multiple 35ms active probe intervals, "a" MUST remain "draining"
    // and 100% of new proxied requests must route to "beta".
    tokio::time::sleep(Duration::from_millis(160)).await;
    let (status, view) = admin_get(admin_addr, READ_TOKEN, "/v1/upstreams").await;
    assert_eq!(status, 200);
    let api_endpoints = view["upstreams"][0]["endpoints"].as_array().unwrap();
    assert_eq!(api_endpoints[0]["id"], "a");
    assert_eq!(api_endpoints[0]["health"], "draining");
    assert_eq!(api_endpoints[0]["eligible"], false);
    assert_eq!(api_endpoints[1]["id"], "b");
    assert_eq!(api_endpoints[1]["health"], "healthy");
    assert_eq!(api_endpoints[1]["eligible"], true);

    for _ in 0..6 {
        let (code, body) = proxy_get(gateway_addr, "/only-b").await;
        assert_eq!(code, 200);
        assert_eq!(body, "beta", "drained endpoint a must receive zero new requests");
    }

    // Repeat drain is idempotent: 200 OK with changed=false.
    let (status, repeat_drain) = admin_post_json(
        admin_addr,
        TOKEN,
        "/v1/upstreams/drain",
        r#"{"upstream":"api","endpoint":"a"}"#,
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(repeat_drain["changed"], false);
    assert_eq!(repeat_drain["health"], "draining");

    // Unknown upstream and unknown endpoint return 404 Not Found.
    let (status, _) = admin_post_json(
        admin_addr,
        TOKEN,
        "/v1/upstreams/drain",
        r#"{"upstream":"missing","endpoint":"a"}"#,
    )
    .await;
    assert_eq!(status, 404);
    let (status, _) = admin_post_json(
        admin_addr,
        TOKEN,
        "/v1/upstreams/drain",
        r#"{"upstream":"api","endpoint":"missing"}"#,
    )
    .await;
    assert_eq!(status, 404);
    let (status, _) = admin_post_json(
        admin_addr,
        TOKEN,
        "/v1/upstreams/undrain",
        r#"{"upstream":"api","endpoint":"missing"}"#,
    )
    .await;
    assert_eq!(status, 404);

    // Draining ALL endpoints of "api" immediately marks upstream readiness unhealthy
    // ("degraded" + "upstream_down" on /v1/config/status, ready=false on /v1/upstreams,
    // and 503 on proxied requests) without waiting for the 5-second census ticker.
    let (status, drained_b) = admin_post_json(
        admin_addr,
        TOKEN,
        "/v1/upstreams/drain",
        r#"{"upstream":"api","endpoint":"b"}"#,
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(drained_b["changed"], true);

    let (status_code, admin_health) = admin_get(admin_addr, READ_TOKEN, "/v1/config/status").await;
    assert_eq!(status_code, 200);
    assert_eq!(admin_health["health"]["state"], "degraded");
    assert_eq!(
        admin_health["health"]["reasons"],
        serde_json::json!(["upstream_down"])
    );
    let (_, all_drained_view) = admin_get(admin_addr, READ_TOKEN, "/v1/upstreams").await;
    assert_eq!(all_drained_view["upstreams"][0]["ready"], false);
    let (proxy_code, _) = proxy_get(gateway_addr, "/when-all-drained").await;
    assert_eq!(proxy_code, 503);

    // Also verify unprobed upstream "zeta-static" restores directly to "healthy" on undrain.
    let (status, _) = admin_post_json(
        admin_addr,
        TOKEN,
        "/v1/upstreams/drain",
        r#"{"upstream":"zeta-static","endpoint":"s1"}"#,
    )
    .await;
    assert_eq!(status, 200);
    let (status, static_undrained) = admin_post_json(
        admin_addr,
        TOKEN,
        "/v1/upstreams/undrain",
        r#"{"upstream":"zeta-static","endpoint":"s1"}"#,
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(static_undrained["changed"], true);
    assert_eq!(static_undrained["health"], "healthy");

    // Undrain "a" and "b" on probed upstream "api": restores immediately to "unknown",
    // publishes census immediately (readiness becomes ready), idempotently returns 200 on
    // repeat undrain, and resumes active probing + load balancing across both backends.
    for ep in ["a", "b"] {
        let (status, restored) = admin_post_json(
            admin_addr,
            TOKEN,
            "/v1/upstreams/undrain",
            &format!(r#"{{"upstream":"api","endpoint":"{ep}"}}"#),
        )
        .await;
        assert_eq!(status, 200);
        assert_eq!(restored["changed"], true);
        assert_eq!(restored["health"], "unknown");
    }

    let (_, admin_health) = admin_get(admin_addr, READ_TOKEN, "/v1/config/status").await;
    assert_eq!(admin_health["health"]["state"], "ready");
    assert_eq!(admin_health["health"]["reasons"], serde_json::json!([]));
    let (_, restored_view) = admin_get(admin_addr, READ_TOKEN, "/v1/upstreams").await;
    assert_eq!(restored_view["upstreams"][0]["ready"], true);

    let (status, repeat_undrain) = admin_post_json(
        admin_addr,
        TOKEN,
        "/v1/upstreams/undrain",
        r#"{"upstream":"api","endpoint":"a"}"#,
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(repeat_undrain["changed"], false);

    // Wait for active probes to re-confirm both "a" and "b" as "healthy".
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let (_, body) = admin_get(admin_addr, READ_TOKEN, "/v1/upstreams").await;
            let endpoints = body["upstreams"][0]["endpoints"].as_array().unwrap();
            if endpoints.iter().all(|ep| ep["health"] == "healthy") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("undrained endpoints should be probed healthy again");

    let mut restored_answers = Vec::new();
    for _ in 0..4 {
        let (code, body) = proxy_get(gateway_addr, "/restored").await;
        assert_eq!(code, 200);
        restored_answers.push(body);
    }
    assert_eq!(
        restored_answers.iter().filter(|b| b.as_str() == "alpha").count(),
        2
    );
    assert_eq!(
        restored_answers.iter().filter(|b| b.as_str() == "beta").count(),
        2
    );

    admin.shutdown().await.unwrap();
    let (_, after_shutdown) = api_after_shutdown_check(&app).await;
    assert_eq!(after_shutdown, StatusCode::SERVICE_UNAVAILABLE);
}

async fn api_after_shutdown_check(app: &Arc<App>) -> ((), StatusCode) {
    let api = AdminApi::new(app, zeroize::Zeroizing::new(TOKEN.into())).unwrap();
    app.shutdown().await;
    let response = api
        .handle(
            Request::builder()
                .method("GET")
                .uri("/v1/upstreams")
                .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
                .body(NeverRead)
                .unwrap(),
        )
        .await;
    ((), response.status())
}
