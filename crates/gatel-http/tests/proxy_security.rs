//! End-to-end proxy security regressions:
//! - Hop-by-hop `Connection` stripping resistance across `forward-auth`, `headers`, and responses
//! - Untrusted client `X-Forwarded-*` stripping vs trusted `forward-auth` `copy-headers`
//! - `Upgrade: h2c` / `HTTP2-Settings` blocking and upstream `101` `Upgrade` verification
//! - Connection-bound `NTLM` / `Negotiate` rejection on pooled upstreams
//! - Streaming HTTP/2 request and response trailer sanitization

mod support;

use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use bytes::Bytes;
use http_body_util::{BodyExt as _, Full, StreamBody};
use hyper::service::service_fn;
use hyper_util::rt::{TokioExecutor, TokioIo};
use support::*;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};

/// An authoriser returning `204` with both `x-auth-user` and `x-forwarded-user`
/// whenever the caller presented `Authorization: Bearer valid-token`.
async fn token_authoriser() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buffer = [0u8; 8192];
                loop {
                    let Ok(read) = stream.read(&mut buffer).await else {
                        return;
                    };
                    if read == 0 {
                        return;
                    }
                    let head = String::from_utf8_lossy(&buffer[..read]);
                    let approved = head.lines().any(|line| {
                        line.to_ascii_lowercase()
                            .starts_with("authorization: bearer valid-token")
                    });
                    let reply = if approved {
                        "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\
                         x-auth-user: alice\r\nx-forwarded-user: alice@example.com\r\n\r\n"
                    } else {
                        "HTTP/1.1 401 Unauthorized\r\nContent-Length: 6\r\n\r\ndenied"
                    };
                    if stream.write_all(reply.as_bytes()).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    address
}

/// An HTTP/1.1 backend that echoes every received header line back in the body.
async fn header_echo_backend() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buffer = [0u8; 8192];
                loop {
                    let Ok(read) = stream.read(&mut buffer).await else {
                        return;
                    };
                    if read == 0 {
                        return;
                    }
                    let raw = String::from_utf8_lossy(&buffer[..read]).into_owned();
                    let head = raw.split_once("\r\n\r\n").map_or(raw.as_str(), |(h, _)| h);
                    let reply = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{head}", head.len());
                    if stream.write_all(reply.as_bytes()).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    address
}

#[tokio::test]
async fn client_connection_tokens_and_forged_x_forwarded_cannot_strip_or_spoof_identity() {
    let auth = token_authoriser().await;
    let app = header_echo_backend().await;
    let port = free_port();
    let gateway = Gateway::new("proxy-sec-conn-strip");
    let outcome = gateway
        .apply(&format!(
            r#"
global {{ http "127.0.0.1:{port}" }}
upstream "auth" {{ endpoint "{auth}" }}
upstream "app" {{ endpoint "{app}" }}
site "*" {{
    route "/protected/*" {{
        forward-auth upstream="auth" path="/verify" {{
            forward-headers "authorization"
            copy-headers "x-auth-user" "x-forwarded-user"
        }}
        headers {{
            request {{ set "x-tenant-id" "acme" }}
        }}
        proxy upstream="app"
    }}
    route "/public/*" {{
        proxy upstream="app"
    }}
}}
"#
        ))
        .await;
    assert!(
        matches!(outcome, gatel_plan::Outcome::Started { .. }),
        "{outcome:?}"
    );

    let reply = request(
        gateway.address(),
        "GET /protected/orders HTTP/1.1\r\n\
         Host: example.com\r\n\
         Authorization: Bearer valid-token\r\n\
         Connection: x-auth-user, x-forwarded-user, x-tenant-id, authorization, x-drop-me, close\r\n\
         X-Auth-User: attacker\r\n\
         X-Forwarded-User: attacker@evil.test\r\n\
         X-Forwarded-Prefix: /admin\r\n\
         X-Forwarded-Uri: /internal\r\n\
         X-Forwarded-Scheme: https\r\n\
         X-Forwarded-Ssl: on\r\n\
         X-Forwarded-Method: DELETE\r\n\
         X-Drop-Me: secret-hop\r\n\r\n",
    )
    .await;
    assert!(reply.starts_with("HTTP/1.1 200"), "{reply}");
    let body = reply.split_once("\r\n\r\n").unwrap().1.to_ascii_lowercase();
    assert!(body.contains("\r\nx-auth-user: alice"), "{body}");
    assert!(body.contains("\r\nx-forwarded-user: alice@example.com"), "{body}");
    assert!(body.contains("\r\nx-tenant-id: acme"), "{body}");
    assert!(body.contains("\r\nauthorization: bearer valid-token"), "{body}");
    assert!(!body.contains("attacker"), "{body}");
    assert!(!body.contains("x-drop-me"), "{body}");
    assert!(!body.contains("x-forwarded-prefix"), "{body}");
    assert!(!body.contains("x-forwarded-uri"), "{body}");
    assert!(!body.contains("x-forwarded-scheme"), "{body}");
    assert!(!body.contains("x-forwarded-ssl"), "{body}");
    assert!(!body.contains("x-forwarded-method"), "{body}");

    // Without forward-auth, client-forged X-Forwarded-User / Prefix / Uri are completely absent.
    let public = request(
        gateway.address(),
        "GET /public/info HTTP/1.1\r\n\
         Host: example.com\r\n\
         X-Forwarded-User: forged-admin\r\n\
         X-Forwarded-Prefix: /forged\r\n\
         X-Forwarded-Uri: /forged\r\n\
         Connection: close\r\n\r\n",
    )
    .await;
    assert!(public.starts_with("HTTP/1.1 200"), "{public}");
    let public_body = public.split_once("\r\n\r\n").unwrap().1.to_ascii_lowercase();
    assert!(!public_body.contains("x-forwarded-user"), "{public_body}");
    assert!(!public_body.contains("x-forwarded-prefix"), "{public_body}");
    assert!(!public_body.contains("x-forwarded-uri"), "{public_body}");

    gateway.stop().await;
}

#[tokio::test]
async fn upstream_connection_header_cannot_strip_response_security_or_cookie_headers() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                if stream.read(&mut buf).await.unwrap_or(0) == 0 {
                    return;
                }
                let raw = "HTTP/1.1 200 OK\r\n\
                           Content-Length: 2\r\n\
                           Connection: content-security-policy, set-cookie, strict-transport-security, x-hop-only\r\n\
                           Content-Security-Policy: default-src 'none'\r\n\
                           Set-Cookie: session=xyz; HttpOnly; Secure\r\n\
                           Strict-Transport-Security: max-age=31536000\r\n\
                           X-Hop-Only: internal\r\n\r\nok";
                let _ = stream.write_all(raw.as_bytes()).await;
            });
        }
    });

    let gateway = Gateway::new("proxy-sec-resp-conn");
    let port = free_port();
    gateway
        .apply(&format!(
            "global {{ http \"127.0.0.1:{port}\" }}\nsite \"*\" {{ route \"/*\" {{ proxy \"{origin}\" }} }}"
        ))
        .await;

    let reply = get(gateway.address(), "/").await;
    let lower = reply.to_ascii_lowercase();
    assert!(reply.starts_with("HTTP/1.1 200"), "{reply}");
    assert!(
        lower.contains("content-security-policy: default-src 'none'\r\n"),
        "{reply}"
    );
    assert!(
        lower.contains("set-cookie: session=xyz; httponly; secure\r\n"),
        "{reply}"
    );
    assert!(
        lower.contains("strict-transport-security: max-age=31536000\r\n"),
        "{reply}"
    );
    assert!(!lower.contains("x-hop-only"), "{reply}");

    gateway.stop().await;
}

#[tokio::test]
async fn h2c_upgrades_are_rejected_and_http2_settings_is_stripped() {
    let app = header_echo_backend().await;
    let gateway = Gateway::new("proxy-sec-h2c");
    let port = free_port();
    gateway
        .apply(&format!(
            "global {{ http \"127.0.0.1:{port}\" }}\nsite \"*\" {{ route \"/*\" {{ proxy \"{app}\" }} }}"
        ))
        .await;

    for raw in [
        "GET / HTTP/1.1\r\nHost: example.com\r\nConnection: Upgrade, HTTP2-Settings\r\nUpgrade: h2c\r\nHTTP2-Settings: AAMAAABkAAQCAAAAAAIAAAAA\r\n\r\n",
        "GET / HTTP/1.1\r\nHost: example.com\r\nConnection: Upgrade\r\nUpgrade: h2c-prior\r\n\r\n",
        "GET / HTTP/1.1\r\nHost: example.com\r\nConnection: Upgrade\r\nUpgrade: WebSocket, H2C\r\n\r\n",
        "GET / HTTP/1.1\r\nHost: example.com\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nUpgrade: h2c\r\n\r\n",
    ] {
        let reply = request(gateway.address(), raw).await;
        assert!(reply.starts_with("HTTP/1.1 400"), "expected 400, got: {reply}");
    }

    // Without `Connection: Upgrade`, stray `Upgrade: h2c` and `HTTP2-Settings` are stripped.
    let stripped = request(
        gateway.address(),
        "GET / HTTP/1.1\r\nHost: example.com\r\nUpgrade: h2c\r\nHTTP2-Settings: AAMAAABkAAQCAAAAAAIAAAAA\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(stripped.starts_with("HTTP/1.1 200"), "{stripped}");
    let body = stripped.split_once("\r\n\r\n").unwrap().1.to_ascii_lowercase();
    assert!(!body.contains("http2-settings"), "{body}");
    assert!(!body.contains("\r\nupgrade:"), "{body}");

    gateway.stop().await;
}

#[tokio::test]
async fn upstream_101_with_missing_or_mismatched_upgrade_fails_closed_while_websocket_tunnels() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let bad_backend = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let Ok(read) = stream.read(&mut buf).await else {
                    return;
                };
                if read == 0 {
                    return;
                }
                let head = String::from_utf8_lossy(&buf[..read]);
                let reply = if head.starts_with("GET /missing ") {
                    "HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\n\r\nsmuggled"
                } else if head.starts_with("GET /mismatch ") {
                    "HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: other-proto\r\n\r\nsmuggled"
                } else {
                    "HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\nsmuggled"
                };
                let _ = stream.write_all(reply.as_bytes()).await;
            });
        }
    });

    let ws_backend = upgrade_backend().await;
    let gateway = Gateway::new("proxy-sec-101");
    let port = free_port();
    gateway
        .apply(&format!(
            r#"
global {{ http "127.0.0.1:{port}" }}
site "*" {{
    route "/ws" {{ proxy "{ws_backend}" }}
    route "/*" {{ proxy "{bad_backend}" }}
}}
"#
        ))
        .await;

    for path in ["/missing", "/mismatch"] {
        let reply = request(
            gateway.address(),
            &format!(
                "GET {path} HTTP/1.1\r\nHost: example.com\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\n"
            ),
        )
        .await;
        assert!(reply.starts_with("HTTP/1.1 502"), "{path}: {reply}");
        assert!(!reply.contains("smuggled"), "{path}: {reply}");
    }

    // Unsolicited 101 on a plain non-upgrade GET also fails closed with 502.
    let unsolicited = request(
        gateway.address(),
        "GET /unsolicited HTTP/1.1\r\nHost: example.com\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(unsolicited.starts_with("HTTP/1.1 502"), "{unsolicited}");
    assert!(!unsolicited.contains("smuggled"), "{unsolicited}");

    // Valid WebSocket 101 (`Upgrade: websocket`) still tunnels normally.
    let mut stream = TcpStream::connect(gateway.address()).await.unwrap();
    stream
        .write_all(
            b"GET /ws HTTP/1.1\r\nHost: example.com\r\nConnection: Upgrade\r\nUpgrade: WebSocket\r\n\r\n",
        )
        .await
        .unwrap();
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        head.push(stream.read_u8().await.unwrap());
    }
    assert!(
        head.starts_with(b"HTTP/1.1 101"),
        "{:?}",
        String::from_utf8_lossy(&head)
    );
    stream.write_all(b"hello").await.unwrap();
    let mut echo = [0u8; 10];
    stream.read_exact(&mut echo).await.unwrap();
    assert_eq!(&echo, b"echo:hello");
    drop(stream);

    gateway.stop().await;
}

#[tokio::test]
async fn ntlm_and_negotiate_auth_are_rejected_before_reaching_pooled_upstreams() {
    let hits = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&hits);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let counted = Arc::clone(&counted);
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                while stream.read(&mut buf).await.unwrap_or(0) > 0 {
                    counted.fetch_add(1, Ordering::Relaxed);
                    let _ = stream
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                        .await;
                }
            });
        }
    });

    let gateway = Gateway::new("proxy-sec-ntlm");
    let port = free_port();
    gateway
        .apply(&format!(
            "global {{ http \"127.0.0.1:{port}\" }}\nsite \"*\" {{ route \"/*\" {{ proxy \"{origin}\" }} }}"
        ))
        .await;

    for auth_line in [
        "Authorization: NTLM TlRMTVNTUAABAAAAB4IIogAAAAAAAAAAAAAAAAAAAAAGAbEdAAAADw==",
        "Authorization: ntlm",
        "Authorization: Negotiate YIIFfQYGKwYBBQUCoIIFcTCCBW2g",
        "Authorization: negotiate",
        "Proxy-Authorization: NTLM TlRMTVNTUAABAAAA",
        "Proxy-Authorization: Negotiate YIIFfQ==",
    ] {
        let reply = request(
            gateway.address(),
            &format!("GET / HTTP/1.1\r\nHost: example.com\r\n{auth_line}\r\nConnection: close\r\n\r\n"),
        )
        .await;
        assert!(
            reply.starts_with("HTTP/1.1 400"),
            "expected 400 for `{auth_line}`, got: {reply}"
        );
    }
    assert_eq!(
        hits.load(Ordering::Relaxed),
        0,
        "connection-bound auth must be rejected before checking out an upstream socket"
    );

    // Bearer and Basic auth continue to work over the upstream pool.
    let ok = request(
        gateway.address(),
        "GET / HTTP/1.1\r\nHost: example.com\r\nAuthorization: Bearer good-token\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(ok.starts_with("HTTP/1.1 200"), "{ok}");
    assert_eq!(hits.load(Ordering::Relaxed), 1);

    gateway.stop().await;
}

#[tokio::test]
async fn streaming_http2_trailers_strip_forbidden_fields_and_keep_benign_metadata() {
    const DIGEST: &str = "sha-256=:X48E9qOokqqrvdts8nOJRJN3OWDUoyWxBf7kbu9DBPE=:";
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let backend_addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            tokio::spawn(async move {
                let service = service_fn(|req: http::Request<hyper::body::Incoming>| async move {
                    let collected = req.into_body().collect().await.unwrap();
                    let trailers = collected.trailers().cloned().unwrap_or_default();
                    let mut names: Vec<String> = trailers
                        .iter()
                        .map(|(k, v)| format!("{}={}", k.as_str(), v.to_str().unwrap_or("?")))
                        .collect();
                    names.sort();
                    let report = names.join(";");
                    let body = Full::new(Bytes::from(report)).with_trailers(async {
                        let mut resp_trailers = http::HeaderMap::new();
                        resp_trailers.insert("grpc-status", http::HeaderValue::from_static("0"));
                        resp_trailers.insert("content-digest", http::HeaderValue::from_static(DIGEST));
                        resp_trailers.insert("repr-digest", http::HeaderValue::from_static(DIGEST));
                        resp_trailers.insert("set-cookie", http::HeaderValue::from_static("evil=1"));
                        resp_trailers.insert("content-type", http::HeaderValue::from_static("text/html"));
                        resp_trailers.insert("content-length", http::HeaderValue::from_static("999"));
                        resp_trailers.insert("content-encoding", http::HeaderValue::from_static("gzip"));
                        resp_trailers.insert("content-range", http::HeaderValue::from_static("bytes 0-1/2"));
                        resp_trailers.insert(
                            "content-disposition",
                            http::HeaderValue::from_static("attachment"),
                        );
                        resp_trailers
                            .insert("content-security-policy", http::HeaderValue::from_static("none"));
                        resp_trailers.insert("x-forwarded-for", http::HeaderValue::from_static("9.9.9.9"));
                        Some(Ok::<_, Infallible>(resp_trailers))
                    });
                    Ok::<_, Infallible>(http::Response::builder().status(200).body(body).unwrap())
                });
                let _ = hyper::server::conn::http2::Builder::new(TokioExecutor::new())
                    .serve_connection(TokioIo::new(tcp), service)
                    .await;
            });
        }
    });

    let gateway = Gateway::new("proxy-sec-h2-trailers");
    let port = free_port();
    let outcome = gateway
        .apply(&format!(
            r#"
global {{ http "127.0.0.1:{port}" }}
upstream "h2app" {{
    endpoint "{backend_addr}"
    protocol "http2"
}}
upstream "h2replay" {{
    endpoint "{backend_addr}"
    protocol "http2"
    retry mode="replay" attempts=2 buffer="16KiB"
}}
site "*" {{
    route "/replay" {{
        headers {{ request {{ set "x-custom-principal" "verified-alice" }} }}
        proxy upstream="h2replay"
    }}
    route "/*" {{
        headers {{ request {{ set "x-custom-principal" "verified-alice" }} }}
        proxy upstream="h2app"
    }}
}}
"#
        ))
        .await;
    assert!(
        matches!(outcome, gatel_plan::Outcome::Started { .. }),
        "{outcome:?}"
    );

    let tcp = TcpStream::connect(gateway.address()).await.unwrap();
    let (mut sender, conn) = hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(tcp))
        .await
        .unwrap();
    let driver = tokio::spawn(conn);

    let build_trailers = || {
        let mut req_trailers = http::HeaderMap::new();
        req_trailers.insert("x-forwarded-for", http::HeaderValue::from_static("1.2.3.4"));
        req_trailers.insert("authorization", http::HeaderValue::from_static("Bearer evil"));
        req_trailers.insert("x-auth-user", http::HeaderValue::from_static("root"));
        req_trailers.insert("cookie", http::HeaderValue::from_static("sid=evil"));
        req_trailers.insert("content-type", http::HeaderValue::from_static("text/html"));
        req_trailers.insert("content-length", http::HeaderValue::from_static("999"));
        req_trailers.insert("content-encoding", http::HeaderValue::from_static("gzip"));
        req_trailers.insert("content-range", http::HeaderValue::from_static("bytes 0-1/2"));
        req_trailers.insert(
            "content-disposition",
            http::HeaderValue::from_static("attachment"),
        );
        req_trailers.insert("content-security-policy", http::HeaderValue::from_static("none"));
        req_trailers.insert(
            "x-custom-principal",
            http::HeaderValue::from_static("forged-root"),
        );
        req_trailers.insert("content-digest", http::HeaderValue::from_static(DIGEST));
        req_trailers.insert("repr-digest", http::HeaderValue::from_static(DIGEST));
        req_trailers.insert("x-checksum", http::HeaderValue::from_static("sha256-ok"));
        req_trailers.insert("grpc-status", http::HeaderValue::from_static("0"));
        req_trailers
    };

    // 1. Streaming HTTP/2 request and response preserve RFC 9530 integrity digests.
    let frames = futures_util::stream::iter([
        Ok::<_, Infallible>(hyper::body::Frame::data(Bytes::from_static(b"payload"))),
        Ok::<_, Infallible>(hyper::body::Frame::trailers(build_trailers())),
    ]);
    let req = http::Request::builder()
        .version(http::Version::HTTP_2)
        .method("POST")
        .uri("http://example.com/rpc")
        .header("te", "trailers")
        .body(StreamBody::new(frames))
        .unwrap();

    let resp = sender.send_request(req).await.unwrap();
    assert_eq!(resp.status(), 200);
    let collected = resp.into_body().collect().await.unwrap();
    let resp_trailers = collected.trailers().cloned().unwrap_or_default();
    let upstream_saw = String::from_utf8(collected.to_bytes().to_vec()).unwrap();

    let expected_trailers =
        format!("content-digest={DIGEST};grpc-status=0;repr-digest={DIGEST};x-checksum=sha256-ok");
    assert_eq!(
        upstream_saw, expected_trailers,
        "unexpected request trailers seen upstream: {upstream_saw}"
    );
    assert_eq!(
        resp_trailers.get("grpc-status").and_then(|v| v.to_str().ok()),
        Some("0")
    );
    assert_eq!(
        resp_trailers.get("content-digest").and_then(|v| v.to_str().ok()),
        Some(DIGEST)
    );
    assert_eq!(
        resp_trailers.get("repr-digest").and_then(|v| v.to_str().ok()),
        Some(DIGEST)
    );
    assert_eq!(
        resp_trailers.len(),
        3,
        "forbidden response trailers leaked to client: {resp_trailers:?}"
    );

    // 2a. Buffered replay HTTP/2 request preserves both `content-digest` and `repr-digest`
    //     when neither collides with the request head.
    let replay_ok_frames = futures_util::stream::iter([
        Ok::<_, Infallible>(hyper::body::Frame::data(Bytes::from_static(b"payload"))),
        Ok::<_, Infallible>(hyper::body::Frame::trailers(build_trailers())),
    ]);
    let replay_ok_req = http::Request::builder()
        .version(http::Version::HTTP_2)
        .method("POST")
        .uri("http://example.com/replay")
        .header("te", "trailers")
        .header("content-length", "7")
        .body(StreamBody::new(replay_ok_frames))
        .unwrap();
    let replay_ok_resp = sender.send_request(replay_ok_req).await.unwrap();
    assert_eq!(replay_ok_resp.status(), 200);
    let replay_ok_saw = String::from_utf8(
        replay_ok_resp
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    assert_eq!(
        replay_ok_saw, expected_trailers,
        "buffered replay must preserve content-digest and repr-digest trailers: {replay_ok_saw}"
    );

    // 2b. Colliding with an existing request header strips `content-digest` from trailers
    //     while `repr-digest` survives.
    let replay_frames = futures_util::stream::iter([
        Ok::<_, Infallible>(hyper::body::Frame::data(Bytes::from_static(b"payload"))),
        Ok::<_, Infallible>(hyper::body::Frame::trailers(build_trailers())),
    ]);
    let replay_req = http::Request::builder()
        .version(http::Version::HTTP_2)
        .method("POST")
        .uri("http://example.com/replay")
        .header("te", "trailers")
        .header("content-length", "7")
        .header("content-digest", DIGEST)
        .body(StreamBody::new(replay_frames))
        .unwrap();
    let replay_resp = sender.send_request(replay_req).await.unwrap();
    assert_eq!(replay_resp.status(), 200);
    let replay_saw = String::from_utf8(
        replay_resp
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    assert_eq!(
        replay_saw,
        format!("grpc-status=0;repr-digest={DIGEST};x-checksum=sha256-ok"),
        "head-colliding content-digest must be stripped while repr-digest survives: {replay_saw}"
    );

    drop(sender);
    let _ = driver.await;
    gateway.stop().await;
}
