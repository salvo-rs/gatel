//! Outbound HTTP/2 pseudo-headers, gRPC trailers, authority preservation, and replay body bounds.

mod support;

use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::Arc;

use bytes::Bytes;
use http_body_util::{BodyExt as _, Full};
use hyper::service::service_fn;
use hyper_util::rt::{TokioExecutor, TokioIo};
use support::*;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

async fn tls_h2_grpc_backend(server_name: &str) -> (SocketAddr, String) {
    let generated = rcgen::generate_simple_self_signed(vec![server_name.to_string()]).unwrap();
    let chain = vec![rustls::pki_types::CertificateDer::from(
        generated.cert.der().to_vec(),
    )];
    let key = rustls::pki_types::PrivateKeyDer::try_from(generated.signing_key.serialize_der()).unwrap();
    let mut config = rustls::ServerConfig::builder_with_provider(gatel_tls::crypto_provider())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(chain, key)
        .unwrap();
    config.alpn_protocols = vec![b"h2".to_vec()];
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                let Ok(tls) = acceptor.accept(tcp).await else {
                    return;
                };
                let service = service_fn(|req: http::Request<hyper::body::Incoming>| async move {
                    let scheme = req.uri().scheme_str().unwrap_or("missing").to_string();
                    let authority = req
                        .uri()
                        .authority()
                        .map(|a| a.as_str())
                        .unwrap_or("missing")
                        .to_string();
                    let has_host_header = req.headers().contains_key(http::header::HOST);
                    let te = req
                        .headers()
                        .get(http::header::TE)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("none")
                        .to_string();
                    let xfh = req
                        .headers()
                        .get("x-forwarded-host")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("none")
                        .to_string();
                    let spoofed_forwarded =
                        req.headers().contains_key("forwarded") || req.headers().contains_key("x-real-ip");
                    let body = format!(
                        "scheme={scheme};authority={authority};host_hdr={has_host_header};te={te};xfh={xfh};spoofed={spoofed_forwarded}"
                    );
                    let body = Full::new(Bytes::from(body)).with_trailers(async {
                        let mut trailers = http::HeaderMap::new();
                        trailers.insert("grpc-status", http::HeaderValue::from_static("0"));
                        Some(Ok::<_, Infallible>(trailers))
                    });
                    Ok::<_, Infallible>(
                        http::Response::builder()
                            .status(200)
                            .header("content-type", "application/grpc")
                            .body(body)
                            .unwrap(),
                    )
                });
                let _ = hyper::server::conn::http2::Builder::new(TokioExecutor::new())
                    .serve_connection(TokioIo::new(tls), service)
                    .await;
            });
        }
    });
    (addr, generated.cert.pem())
}

#[tokio::test]
async fn outbound_http2_over_tls_sends_https_scheme_authority_te_trailers_and_grpc_trailers() {
    let gateway = Gateway::new("h2-tls-grpc");
    let port = free_port();
    let (backend_addr, ca_pem) = tls_h2_grpc_backend("grpc.internal").await;
    std::fs::write(gateway.directory.join("ca.pem"), ca_pem).unwrap();

    let outcome = gateway
        .apply(&format!(
            r#"
global {{ http "127.0.0.1:{port}" }}
upstream "grpc" {{
    endpoint "{backend_addr}"
    protocol "http2"
    tls server-name="grpc.internal" ca="file:ca.pem"
}}
site "*" {{
    route "/*" {{ proxy upstream="grpc" }}
}}
"#
        ))
        .await;
    assert!(
        matches!(outcome, gatel_plan::Outcome::Started { .. }),
        "{outcome:?}"
    );

    let tcp = tokio::net::TcpStream::connect(gateway.address()).await.unwrap();
    let (mut sender, conn) = hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(tcp))
        .await
        .unwrap();
    let driver = tokio::spawn(conn);

    let req = http::Request::builder()
        .version(http::Version::HTTP_2)
        .method("POST")
        .uri("http://grpc.internal:8443/pkg.Svc/Call")
        .header("te", "trailers")
        .header("content-type", "application/grpc")
        .header("forwarded", "for=1.2.3.4;proto=https")
        .header("x-real-ip", "1.2.3.4")
        .body(Full::new(Bytes::from_static(b"\x00\x00\x00\x00\x00")))
        .unwrap();
    let resp = sender.send_request(req).await.unwrap();
    assert_eq!(resp.status(), 200);
    let collected = resp.into_body().collect().await.unwrap();
    let trailers = collected.trailers().cloned().unwrap_or_default();
    let text = String::from_utf8(collected.to_bytes().to_vec()).unwrap();

    assert!(text.contains("scheme=https;"), "{text}");
    assert!(text.contains("authority=grpc.internal:8443;"), "{text}");
    assert!(text.contains("host_hdr=false;"), "{text}");
    assert!(text.contains("te=trailers;"), "{text}");
    assert!(text.contains("xfh=grpc.internal:8443;"), "{text}");
    assert!(text.contains("spoofed=false"), "{text}");
    assert_eq!(
        trailers.get("grpc-status").and_then(|v| v.to_str().ok()),
        Some("0")
    );

    drop(sender);
    let _ = driver.await;
    gateway.stop().await;
}

#[tokio::test]
async fn outbound_http1_preserves_ipv6_brackets_and_ports_in_host_and_forwarded_host() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let backend_addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let Ok(n) = socket.read(&mut buf).await else {
                    return;
                };
                let head = String::from_utf8_lossy(&buf[..n]).into_owned();
                let resp = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{head}", head.len());
                let _ = socket.write_all(resp.as_bytes()).await;
            });
        }
    });

    let gateway = Gateway::new("h1-ipv6-host");
    let port = free_port();
    gateway
        .apply(&format!(
            r#"
global {{ http "127.0.0.1:{port}" }}
site "*" {{ route "/*" {{ proxy "{backend_addr}" }} }}
"#
        ))
        .await;

    let reply = request(
        gateway.address(),
        "GET /check HTTP/1.1\r\nHost: [::1]:8080\r\nForwarded: for=1.1.1.1\r\nX-Real-IP: 1.1.1.1\r\nConnection: close\r\n\r\n",
    )
    .await;
    let lower = reply.to_ascii_lowercase();
    assert!(lower.contains("host: [::1]:8080\r\n"), "{reply}");
    assert!(lower.contains("x-forwarded-host: [::1]:8080\r\n"), "{reply}");
    assert!(!lower.contains("\r\nforwarded:"), "{reply}");
    assert!(!lower.contains("\r\nx-real-ip:"), "{reply}");
    gateway.stop().await;
}

#[tokio::test]
async fn stalled_replay_request_body_times_out_instead_of_hanging_forever() {
    let upstream = backend("ok").await;
    let gateway = Gateway::new("replay-body-timeout");
    let port = free_port();
    let outcome = gateway
        .apply(&format!(
            r#"
global {{ http "127.0.0.1:{port}" }}
upstream "api" {{
    endpoint "{upstream}"
    retry attempts=2 mode="replay" buffer="64KiB"
    timeouts queue="50ms" connect="200ms" response-head="200ms" body-idle="150ms" overall="600ms"
}}
site "*" {{ route "/*" {{ proxy upstream="api" }} }}
"#
        ))
        .await;
    assert!(
        matches!(outcome, gatel_plan::Outcome::Started { .. }),
        "{outcome:?}"
    );

    let mut client = tokio::net::TcpStream::connect(gateway.address()).await.unwrap();
    client
        .write_all(b"POST /upload HTTP/1.1\r\nHost: example.com\r\nContent-Length: 32\r\n\r\n")
        .await
        .unwrap();

    let mut buf = Vec::new();
    let read = tokio::time::timeout(std::time::Duration::from_secs(3), client.read_to_end(&mut buf))
        .await
        .expect("gateway hung waiting for replay body");
    assert!(read.is_ok());
    let text = String::from_utf8_lossy(&buf);
    assert!(
        text.starts_with("HTTP/1.1 400") || text.starts_with("HTTP/1.1 504"),
        "expected bounded timeout/client-body refusal, got: {text}"
    );
    gateway.stop().await;
}

#[tokio::test]
async fn conflicting_uri_authority_and_host_header_is_rejected_before_routing() {
    let upstream = backend("public-backend").await;
    let gateway = Gateway::new("conflicting-authority");
    let port = free_port();
    let outcome = gateway
        .apply(&format!(
            r#"
global {{ http "127.0.0.1:{port}" }}
site "admin.example" {{
    route "/*" {{ respond status=403 "forbidden" }}
}}
site "public.example" {{
    route "/*" {{ proxy "{upstream}" }}
}}
"#
        ))
        .await;
    assert!(
        matches!(outcome, gatel_plan::Outcome::Started { .. }),
        "{outcome:?}"
    );

    let mismatched = request(
        gateway.address(),
        "GET http://admin.example/private HTTP/1.1\r\nHost: public.example\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(mismatched.starts_with("HTTP/1.1 400"), "{mismatched}");
    assert!(!mismatched.contains("public-backend"), "{mismatched}");

    let duplicated = request(
        gateway.address(),
        "GET / HTTP/1.1\r\nHost: public.example\r\nHost: admin.example\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(duplicated.starts_with("HTTP/1.1 400"), "{duplicated}");

    let aligned = request(
        gateway.address(),
        "GET http://public.example/ok HTTP/1.1\r\nHost: PUBLIC.EXAMPLE\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(aligned.starts_with("HTTP/1.1 200"), "{aligned}");
    assert!(aligned.contains("public-backend"), "{aligned}");
    gateway.stop().await;
}
