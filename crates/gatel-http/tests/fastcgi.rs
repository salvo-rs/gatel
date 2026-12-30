mod support;
use std::collections::BTreeMap;

use support::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

async fn record(stream: &mut TcpStream) -> (u8, Vec<u8>) {
    let mut prefix = [0; 8];
    stream.read_exact(&mut prefix).await.unwrap();
    assert_eq!(&prefix[..1], &[1]);
    assert_eq!(&prefix[2..4], &[0, 1]);
    let mut bytes = vec![0; u16::from_be_bytes([prefix[4], prefix[5]]) as usize];
    stream.read_exact(&mut bytes).await.unwrap();
    let mut padding = vec![0; prefix[6] as usize];
    stream.read_exact(&mut padding).await.unwrap();
    (prefix[1], bytes)
}
async fn send(stream: &mut TcpStream, kind: u8, bytes: &[u8]) {
    let len = (bytes.len() as u16).to_be_bytes();
    stream
        .write_all(&[1, kind, 0, 1, len[0], len[1], 0, 0])
        .await
        .unwrap();
    stream.write_all(bytes).await.unwrap();
}
fn decode_params(mut bytes: &[u8]) -> BTreeMap<String, String> {
    fn length(bytes: &mut &[u8]) -> usize {
        let first = bytes[0];
        if first < 128 {
            *bytes = &bytes[1..];
            first as usize
        } else {
            let value = u32::from_be_bytes(bytes[..4].try_into().unwrap()) & 0x7fffffff;
            *bytes = &bytes[4..];
            value as usize
        }
    }
    let mut result = BTreeMap::new();
    while !bytes.is_empty() {
        let name = length(&mut bytes);
        let value = length(&mut bytes);
        result.insert(
            String::from_utf8(bytes[..name].to_vec()).unwrap(),
            String::from_utf8(bytes[name..name + value].to_vec()).unwrap(),
        );
        bytes = &bytes[name + value..];
    }
    result
}

#[tokio::test]
async fn chunked_buffer_is_opt_in_bounded_and_releases_capacity_after_timeout() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let mut gateway = Gateway::new("fastcgi-buffer");
    gateway.registry = gatel_plan::Registry::builder()
        .bundle(gatel_bundle_std::bundle())
        .bundle(gatel_fastcgi::bundle())
        .build()
        .unwrap();
    std::fs::write(gateway.directory.join("index.php"), "<?php").unwrap();
    let port = free_port();
    let config = |enabled: bool| {
        format!(
            r#"global {{ http "127.0.0.1:{port}"; }}
site "*" {{ route "/*" {{ fastcgi "{address}" root="." script="index.php" buffer-unknown=#{enabled} max-buffer=5 concurrency=1 timeout=1; }} }}"#
        )
    };
    gateway.apply(&config(false)).await;
    let chunked = "POST / HTTP/1.1\r\nHost: test\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
    let response = request(gateway.address(), &format!("{chunked}5\r\nhello\r\n0\r\n\r\n")).await;
    assert!(response.starts_with("HTTP/1.1 411"), "{response}");
    gateway.apply(&config(true)).await;
    let response = request(gateway.address(), &format!("{chunked}6\r\nhello!\r\n0\r\n\r\n")).await;
    assert!(response.starts_with("HTTP/1.1 413"), "{response}");
    let mut slow = TcpStream::connect(gateway.address()).await.unwrap();
    slow.write_all(format!("{chunked}1\r\nx\r\n").as_bytes())
        .await
        .unwrap();
    let mut response = String::new();
    tokio::time::timeout(
        std::time::Duration::from_secs(3),
        slow.read_to_string(&mut response),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(response.starts_with("HTTP/1.1 408"), "{response}");
    // None of the rejected requests may reach the backend.
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(50), listener.accept())
            .await
            .is_err()
    );
    let peer = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        assert_eq!(record(&mut stream).await.0, 1);
        let mut params = Vec::new();
        loop {
            let (kind, data) = record(&mut stream).await;
            assert_eq!(kind, 4);
            if data.is_empty() {
                break;
            }
            params.extend(data);
        }
        assert_eq!(decode_params(&params)["CONTENT_LENGTH"], "5");
        let mut body = Vec::new();
        loop {
            let (kind, data) = record(&mut stream).await;
            assert_eq!(kind, 5);
            if data.is_empty() {
                break;
            }
            body.extend(data);
        }
        assert_eq!(body, b"hello");
        send(
            &mut stream,
            6,
            b"Content-Type: text/plain\nContent-Length: 2\n\nok",
        )
        .await;
        send(&mut stream, 3, &[0; 8]).await;
    });
    let response = request(
        gateway.address(),
        &format!("{chunked}2\r\nhe\r\n3\r\nllo\r\n0\r\n\r\n"),
    )
    .await;
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    assert!(response.ends_with("ok"), "{response}");
    peer.await.unwrap();
    gateway.stop().await;
}

#[tokio::test]
async fn host_and_middleware_body_limits_remain_413_through_fastcgi_buffering() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let mut gateway = Gateway::new("fastcgi-guard-errors");
    gateway.registry = gatel_plan::Registry::builder()
        .bundle(gatel_bundle_std::bundle())
        .bundle(gatel_fastcgi::bundle())
        .build()
        .unwrap();
    std::fs::write(gateway.directory.join("index.php"), "<?php").unwrap();
    let port = free_port();
    for (global, guard) in [("limits body=4;", ""), ("", "body-limit 4;")] {
        let outcome = gateway.apply(&format!(r#"global {{ http "127.0.0.1:{port}"; {global} }}
site "*" {{ route "/*" {{ {guard} fastcgi "{address}" root="." script="index.php" buffer-unknown=#true; }} }}"#)).await;
        assert!(
            matches!(
                outcome,
                gatel_plan::Outcome::Started { .. } | gatel_plan::Outcome::Reloaded { .. }
            ),
            "{outcome:?}"
        );
        let response = request(gateway.address(), "POST / HTTP/1.1\r\nHost: test\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n5\r\nhello\r\n0\r\n\r\n").await;
        assert!(response.starts_with("HTTP/1.1 413"), "{response}");
    }
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(50), listener.accept())
            .await
            .is_err()
    );
    gateway.stop().await;
}

#[tokio::test]
async fn late_application_failure_cannot_satisfy_http_content_length() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (release, wait) = tokio::sync::oneshot::channel();
    let peer = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        record(&mut stream).await;
        loop {
            if record(&mut stream).await.1.is_empty() {
                break;
            }
        }
        record(&mut stream).await;
        send(
            &mut stream,
            6,
            b"Content-Type: text/plain\nContent-Length: 5\n\nhello",
        )
        .await;
        wait.await.unwrap();
        send(&mut stream, 6, b"").await;
        send(&mut stream, 3, &[0, 0, 0, 7, 0, 0, 0, 0]).await;
    });
    let mut gateway = Gateway::new("fastcgi-late-error");
    gateway.registry = gatel_plan::Registry::builder()
        .bundle(gatel_bundle_std::bundle())
        .bundle(gatel_fastcgi::bundle())
        .build()
        .unwrap();
    std::fs::write(gateway.directory.join("index.php"), "<?php").unwrap();
    let port = free_port();
    gateway
        .apply(&format!(
            r#"global {{ http "127.0.0.1:{port}"; }}
site "*" {{ route "/*" {{ fastcgi "{address}" root="." script="index.php"; }} }}"#
        ))
        .await;
    let mut client = TcpStream::connect(gateway.address()).await.unwrap();
    client
        .write_all(b"GET / HTTP/1.1\r\nHost: test\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        head.push(client.read_u8().await.unwrap());
    }
    let mut first = [0; 4];
    tokio::time::timeout(std::time::Duration::from_secs(1), client.read_exact(&mut first))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&first, b"hell", "response must still stream before END_REQUEST");
    release.send(()).unwrap();
    let mut tail = Vec::new();
    let result = tokio::time::timeout(std::time::Duration::from_secs(1), client.read_to_end(&mut tail)).await;
    assert!(result.is_ok()); // EOF or reset, but never the withheld fifth byte.
    assert!(tail.is_empty());
    peer.await.unwrap();
    gateway.stop().await;
}

#[tokio::test]
#[ignore = "requires explicit GATEL_PHP_FPM_ADDR and example scripts mounted at /app in FPM"]
async fn real_php_fpm_get_post_and_head() {
    let address = std::env::var("GATEL_PHP_FPM_ADDR").expect("explicit test FPM address");
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../plugins/fastcgi/examples")
        .canonicalize()
        .unwrap()
        .to_str()
        .unwrap()
        .replace('\\', "/")
        .trim_start_matches("//?/")
        .to_string();
    let mut gateway = Gateway::new("php-fpm-interop");
    gateway.registry = gatel_plan::Registry::builder()
        .bundle(gatel_bundle_std::bundle())
        .bundle(gatel_fastcgi::bundle())
        .build()
        .unwrap();
    let port = free_port();
    let outcome = gateway
        .apply(&format!(
            r#"global {{ http "127.0.0.1:{port}"; }}
site "*" {{ route "/*" {{ fastcgi "{address}" root="{root}" script="index.php" remote-root="/app"; }} }}"#
        ))
        .await;
    assert!(
        matches!(outcome, gatel_plan::Outcome::Started { .. }),
        "{outcome:?}"
    );
    for method in ["GET", "POST", "HEAD"] {
        let (path, body) = if method == "POST" {
            ("/?echo=1", "real-upload")
        } else {
            ("/", "")
        };
        let response = request(gateway.address(), &format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())).await;
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        if method == "POST" {
            assert!(response.ends_with("real-upload"), "{response}");
        } else if method != "HEAD" {
            assert!(response.contains("Hello from FastCGI"), "{response}");
        } else {
            assert!(response.ends_with("\r\n\r\n"), "{response}");
        }
    }
    gateway.stop().await;
}

#[tokio::test]
async fn real_tcp_terminal_maps_environment_streams_and_handles_head() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let peer = tokio::spawn(async move {
        for head in [false, true] {
            let (mut stream, _) = listener.accept().await.unwrap();
            assert_eq!(record(&mut stream).await.0, 1);
            let mut params = Vec::new();
            loop {
                let (kind, data) = record(&mut stream).await;
                assert_eq!(kind, 4);
                if data.is_empty() {
                    break;
                }
                params.extend(data);
            }
            let env = decode_params(&params);
            assert!(env["SCRIPT_FILENAME"].ends_with("index.php"));
            assert_eq!(env["SCRIPT_NAME"], "/index.php");
            assert_eq!(env["PATH_INFO"], "/item");
            assert_eq!(env["QUERY_STRING"], "x=1");
            assert_eq!(env["SERVER_PROTOCOL"], "HTTP/1.1");
            assert_eq!(env["SERVER_NAME"], "example.test");
            assert!(!env.contains_key("HTTP_PROXY"));
            assert!(!env.contains_key("HTTP_AUTHORIZATION"));
            assert!(!env.contains_key("HTTP_X_REMOVE"));
            let mut body = Vec::new();
            loop {
                let (kind, data) = record(&mut stream).await;
                assert_eq!(kind, 5);
                if data.is_empty() {
                    break;
                }
                body.extend(data);
            }
            assert_eq!(body, if head { b"".as_slice() } else { b"hello".as_slice() });
            send(
                &mut stream,
                6,
                b"Content-Type: text/plain\r\nContent-Length: 5\r\n\r\n",
            )
            .await;
            if !head {
                send(&mut stream, 6, b"world").await;
            }
            send(&mut stream, 6, b"").await;
            send(&mut stream, 3, &[0; 8]).await;
        }
    });
    let mut gateway = Gateway::new("fastcgi-terminal");
    gateway.registry = gatel_plan::Registry::builder()
        .bundle(gatel_bundle_std::bundle())
        .bundle(gatel_fastcgi::bundle())
        .build()
        .unwrap();
    std::fs::write(gateway.directory.join("index.php"), "<?php echo 'world';").unwrap();
    let port = free_port();
    let outcome = gateway
        .apply(&format!(
            r#"
global {{ http "127.0.0.1:{port}"; }}
site "*" {{ route "/*" {{ fastcgi "{address}" root="." script="index.php" server-name="example.test"; }} }}
"#
        ))
        .await;
    assert!(
        matches!(outcome, gatel_plan::Outcome::Started { .. }),
        "{outcome:?}"
    );
    let response = request(gateway.address(), "POST /index.php/item?x=1 HTTP/1.1\r\nHost: untrusted\r\nContent-Length: 5\r\nProxy: attacker\r\nAuthorization: secret\r\nX-Remove: secret\r\nConnection: close, x-remove\r\n\r\nhello").await;
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    assert!(response.ends_with("world"), "{response}");
    let response = request(
        gateway.address(),
        "HEAD /index.php/item?x=1 HTTP/1.1\r\nHost: test\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    assert!(response.ends_with("\r\n\r\n"));
    peer.await.unwrap();
    gateway.stop().await;
}

#[tokio::test]
async fn hostname_target_reuses_keep_alive_connections_and_recovers_after_peer_close() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let backend_port = listener.local_addr().unwrap().port();
    let accepts = Arc::new(AtomicUsize::new(0));
    let accepted = accepts.clone();
    let peer = tokio::spawn(async move {
        // First connection serves 3 sequential keep-alive requests, then closes
        // (simulating PHP-FPM pm.max_requests). Second connection serves the 4th.
        for max_requests in [3_usize, 1] {
            let (mut stream, _) = listener.accept().await.unwrap();
            accepted.fetch_add(1, Ordering::SeqCst);
            for turn in 0..max_requests {
                let (kind, begin) = record(&mut stream).await;
                assert_eq!(kind, 1);
                assert_eq!(begin[2], 1, "FCGI_KEEP_CONN must be set");
                let mut params = Vec::new();
                loop {
                    let (kind, data) = record(&mut stream).await;
                    assert_eq!(kind, 4);
                    if data.is_empty() {
                        break;
                    }
                    params.extend(data);
                }
                let env = decode_params(&params);
                let mut stdin = Vec::new();
                loop {
                    let (kind, chunk) = record(&mut stream).await;
                    assert_eq!(kind, 5);
                    if chunk.is_empty() {
                        break;
                    }
                    stdin.extend(chunk);
                }
                let token = if stdin.is_empty() {
                    env["QUERY_STRING"].clone()
                } else {
                    String::from_utf8_lossy(&stdin).into_owned()
                };
                let reply = format!("turn={turn}:{token}");
                send(
                    &mut stream,
                    6,
                    format!(
                        "Content-Type: text/plain\r\nContent-Length: {}\r\n\r\n{reply}",
                        reply.len()
                    )
                    .as_bytes(),
                )
                .await;
                send(&mut stream, 6, b"").await;
                send(&mut stream, 3, &[0; 8]).await;
            }
            drop(stream);
        }
    });

    let mut gateway = Gateway::new("fastcgi-hostname-keepalive");
    gateway.registry = gatel_plan::Registry::builder()
        .bundle(gatel_bundle_std::bundle())
        .bundle(gatel_fastcgi::bundle())
        .build()
        .unwrap();
    std::fs::write(gateway.directory.join("index.php"), "<?php").unwrap();
    let port = free_port();
    let outcome = gateway
        .apply(&format!(
            r#"global {{ http "127.0.0.1:{port}"; }}
site "*" {{ route "/*" {{ fastcgi "localhost:{backend_port}" root="." script="index.php"; }} }}"#
        ))
        .await;
    assert!(
        matches!(outcome, gatel_plan::Outcome::Started { .. }),
        "{outcome:?}"
    );

    for (expected_turn, method, query, payload) in [
        (0, "POST", "", "a"),
        (1, "GET", "second", ""),
        (2, "POST", "", "bc"),
        (0, "GET", "after-close", ""),
    ] {
        let target = if query.is_empty() {
            "/".to_string()
        } else {
            format!("/?{query}")
        };
        let raw = if method == "GET" {
            format!("GET {target} HTTP/1.1\r\nHost: test\r\nConnection: close\r\n\r\n")
        } else {
            format!(
                "POST {target} HTTP/1.1\r\nHost: test\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                payload.len()
            )
        };
        let token = if payload.is_empty() { query } else { payload };
        let response = request(gateway.address(), &raw).await;
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        assert!(
            response.ends_with(&format!("turn={expected_turn}:{token}")),
            "{response}"
        );
        if expected_turn == 2 {
            assert_eq!(
                accepts.load(Ordering::SeqCst),
                1,
                "first three requests must reuse one FastCGI TCP connection"
            );
        }
    }
    assert_eq!(accepts.load(Ordering::SeqCst), 2);
    peer.await.unwrap();
    gateway.stop().await;
}

#[tokio::test]
async fn non_idempotent_post_is_never_replayed_after_backend_reads_request_and_closes() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let backend_port = listener.local_addr().unwrap().port();
    let accepts = Arc::new(AtomicUsize::new(0));
    let post_executions = Arc::new(AtomicUsize::new(0));
    let accepted = accepts.clone();
    let executed = post_executions.clone();

    let peer = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        accepted.fetch_add(1, Ordering::SeqCst);

        // Request 1 (GET /health): completes cleanly and stays open for keep-alive reuse.
        let (kind, begin) = record(&mut stream).await;
        assert_eq!(kind, 1);
        assert_eq!(begin[2], 1, "FCGI_KEEP_CONN must be set");
        while !record(&mut stream).await.1.is_empty() {}
        assert!(record(&mut stream).await.1.is_empty());
        send(
            &mut stream,
            6,
            b"Content-Type: text/plain\r\nContent-Length: 2\r\n\r\nok",
        )
        .await;
        send(&mut stream, 6, b"").await;
        send(&mut stream, 3, &[0; 8]).await;

        // Request 2 (POST /orders) on the reused connection: backend reads the full
        // state-changing request, mutates state once, and drops the connection
        // before writing any response byte.
        let (kind, _) = record(&mut stream).await;
        assert_eq!(kind, 1);
        let mut params = Vec::new();
        loop {
            let (kind, data) = record(&mut stream).await;
            assert_eq!(kind, 4);
            if data.is_empty() {
                break;
            }
            params.extend(data);
        }
        let env = decode_params(&params);
        assert_eq!(env["REQUEST_METHOD"], "POST");
        let mut stdin = Vec::new();
        loop {
            let (kind, chunk) = record(&mut stream).await;
            assert_eq!(kind, 5);
            if chunk.is_empty() {
                break;
            }
            stdin.extend(chunk);
        }
        assert_eq!(stdin, b"item=1");
        executed.fetch_add(1, Ordering::SeqCst);
        drop(stream);

        // Guard listener briefly so any forbidden retry attempt would be caught.
        if let Ok(Ok((mut replay_stream, _))) =
            tokio::time::timeout(std::time::Duration::from_millis(150), listener.accept()).await
        {
            accepted.fetch_add(1, Ordering::SeqCst);
            let _ = record(&mut replay_stream).await;
            executed.fetch_add(1, Ordering::SeqCst);
        }
    });

    let mut gateway = Gateway::new("fastcgi-post-no-replay");
    gateway.registry = gatel_plan::Registry::builder()
        .bundle(gatel_bundle_std::bundle())
        .bundle(gatel_fastcgi::bundle())
        .build()
        .unwrap();
    std::fs::write(gateway.directory.join("index.php"), "<?php").unwrap();
    let port = free_port();
    gateway
        .apply(&format!(
            r#"global {{ http "127.0.0.1:{port}"; }}
site "*" {{ route "/*" {{ fastcgi "localhost:{backend_port}" root="." script="index.php"; }} }}"#
        ))
        .await;

    let first = request(
        gateway.address(),
        "GET /health HTTP/1.1\r\nHost: test\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(first.starts_with("HTTP/1.1 200"), "{first}");

    let second = request(
        gateway.address(),
        "POST /orders HTTP/1.1\r\nHost: test\r\nContent-Length: 6\r\nConnection: close\r\n\r\nitem=1",
    )
    .await;
    assert!(second.starts_with("HTTP/1.1 502"), "{second}");

    peer.await.unwrap();
    assert_eq!(
        post_executions.load(Ordering::SeqCst),
        1,
        "non-idempotent POST must never execute twice when backend closes before response"
    );
    assert_eq!(
        accepts.load(Ordering::SeqCst),
        1,
        "Gatel must not dial a retry connection after transmitting POST bytes"
    );
    gateway.stop().await;
}

#[tokio::test]
async fn idempotent_get_retries_once_when_reused_connection_closes_after_request_write() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let backend_port = listener.local_addr().unwrap().port();
    let accepts = Arc::new(AtomicUsize::new(0));
    let get_attempts = Arc::new(AtomicUsize::new(0));
    let accepted = accepts.clone();
    let attempts = get_attempts.clone();

    let peer = tokio::spawn(async move {
        // Connection 1: serve warmup GET, then read second GET and close without responding.
        let (mut stream, _) = listener.accept().await.unwrap();
        accepted.fetch_add(1, Ordering::SeqCst);

        assert_eq!(record(&mut stream).await.0, 1);
        while !record(&mut stream).await.1.is_empty() {}
        assert!(record(&mut stream).await.1.is_empty());
        send(
            &mut stream,
            6,
            b"Content-Type: text/plain\r\nContent-Length: 4\r\n\r\nwarm",
        )
        .await;
        send(&mut stream, 6, b"").await;
        send(&mut stream, 3, &[0; 8]).await;

        assert_eq!(record(&mut stream).await.0, 1);
        while !record(&mut stream).await.1.is_empty() {}
        assert!(record(&mut stream).await.1.is_empty());
        attempts.fetch_add(1, Ordering::SeqCst);
        drop(stream);

        // Connection 2: serve the transparent retry of the idempotent GET.
        let (mut retry_stream, _) = listener.accept().await.unwrap();
        accepted.fetch_add(1, Ordering::SeqCst);
        assert_eq!(record(&mut retry_stream).await.0, 1);
        while !record(&mut retry_stream).await.1.is_empty() {}
        assert!(record(&mut retry_stream).await.1.is_empty());
        attempts.fetch_add(1, Ordering::SeqCst);
        send(
            &mut retry_stream,
            6,
            b"Content-Type: text/plain\r\nContent-Length: 9\r\n\r\nrecovered",
        )
        .await;
        send(&mut retry_stream, 6, b"").await;
        send(&mut retry_stream, 3, &[0; 8]).await;
    });

    let mut gateway = Gateway::new("fastcgi-get-stale-retry");
    gateway.registry = gatel_plan::Registry::builder()
        .bundle(gatel_bundle_std::bundle())
        .bundle(gatel_fastcgi::bundle())
        .build()
        .unwrap();
    std::fs::write(gateway.directory.join("index.php"), "<?php").unwrap();
    let port = free_port();
    gateway
        .apply(&format!(
            r#"global {{ http "127.0.0.1:{port}"; }}
site "*" {{ route "/*" {{ fastcgi "localhost:{backend_port}" root="." script="index.php"; }} }}"#
        ))
        .await;

    let warm = request(
        gateway.address(),
        "GET /warm HTTP/1.1\r\nHost: test\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(warm.starts_with("HTTP/1.1 200"), "{warm}");

    let retried = request(
        gateway.address(),
        "GET /items HTTP/1.1\r\nHost: test\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(retried.starts_with("HTTP/1.1 200"), "{retried}");
    assert!(retried.ends_with("recovered"), "{retried}");

    peer.await.unwrap();
    assert_eq!(get_attempts.load(Ordering::SeqCst), 2);
    assert_eq!(accepts.load(Ordering::SeqCst), 2);
    gateway.stop().await;
}

#[tokio::test]
async fn pooled_connection_delivers_early_response_while_small_upload_is_stalled() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let backend_port = listener.local_addr().unwrap().port();
    let accepts = Arc::new(AtomicUsize::new(0));
    let accepted = accepts.clone();

    let peer = tokio::spawn(async move {
        // Connection 1: serve warmup GET so the connection is parked in IdlePool,
        // then reject the second request immediately from FCGI_PARAMS while the
        // client's small upload is still stalled.
        let (mut stream, _) = listener.accept().await.unwrap();
        accepted.fetch_add(1, Ordering::SeqCst);

        assert_eq!(record(&mut stream).await.0, 1);
        while !record(&mut stream).await.1.is_empty() {}
        assert!(record(&mut stream).await.1.is_empty());
        send(
            &mut stream,
            6,
            b"Content-Type: text/plain\r\nContent-Length: 4\r\n\r\nwarm",
        )
        .await;
        send(&mut stream, 6, b"").await;
        send(&mut stream, 3, &[0; 8]).await;

        assert_eq!(record(&mut stream).await.0, 1);
        let mut params = Vec::new();
        loop {
            let (kind, data) = record(&mut stream).await;
            assert_eq!(kind, 4);
            if data.is_empty() {
                break;
            }
            params.extend(data);
        }
        let env = decode_params(&params);
        assert_eq!(env["CONTENT_LENGTH"], "1024");
        send(
            &mut stream,
            6,
            b"Status: 401 Unauthorized\r\nContent-Type: text/plain\r\nContent-Length: 6\r\n\r\ndenied",
        )
        .await;
        send(&mut stream, 6, b"").await;
        send(&mut stream, 3, &[0; 8]).await;

        // Dirty transport from an unfinished upload must not be reused: the next
        // request must arrive on a fresh FastCGI connection.
        let (mut fresh_stream, _) = listener.accept().await.unwrap();
        accepted.fetch_add(1, Ordering::SeqCst);
        assert_eq!(record(&mut fresh_stream).await.0, 1);
        while !record(&mut fresh_stream).await.1.is_empty() {}
        assert!(record(&mut fresh_stream).await.1.is_empty());
        send(
            &mut fresh_stream,
            6,
            b"Content-Type: text/plain\r\nContent-Length: 5\r\n\r\nafter",
        )
        .await;
        send(&mut fresh_stream, 6, b"").await;
        send(&mut fresh_stream, 3, &[0; 8]).await;
    });

    let mut gateway = Gateway::new("fastcgi-pooled-early-response");
    gateway.registry = gatel_plan::Registry::builder()
        .bundle(gatel_bundle_std::bundle())
        .bundle(gatel_fastcgi::bundle())
        .build()
        .unwrap();
    std::fs::write(gateway.directory.join("index.php"), "<?php").unwrap();
    let port = free_port();
    gateway
        .apply(&format!(
            r#"global {{ http "127.0.0.1:{port}"; }}
site "*" {{ route "/*" {{ fastcgi "localhost:{backend_port}" root="." script="index.php" timeout=5 idle-timeout=5; }} }}"#
        ))
        .await;

    let warm = request(
        gateway.address(),
        "GET /warm HTTP/1.1\r\nHost: test\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(warm.starts_with("HTTP/1.1 200"), "{warm}");

    // Send headers declaring 1024 bytes (<= 64 KiB replay limit), write only a
    // few bytes, and hold the upload open without finishing the body.
    let started = Instant::now();
    let mut stalled_client = TcpStream::connect(gateway.address()).await.unwrap();
    stalled_client
        .write_all(
            b"POST /protected HTTP/1.1\r\nHost: test\r\nContent-Length: 1024\r\nConnection: close\r\n\r\npart",
        )
        .await
        .unwrap();
    stalled_client.flush().await.unwrap();

    let mut raw = Vec::new();
    let mut chunk = [0u8; 512];
    loop {
        let read = tokio::time::timeout(Duration::from_secs(1), stalled_client.read(&mut chunk))
            .await
            .expect("early FastCGI rejection must not wait for stalled upload")
            .unwrap();
        if read == 0 {
            break;
        }
        raw.extend_from_slice(&chunk[..read]);
        let text = String::from_utf8_lossy(&raw);
        if let Some((_, body)) = text.split_once("\r\n\r\n")
            && body.len() >= 6
        {
            break;
        }
    }
    let elapsed = started.elapsed();
    let early = String::from_utf8_lossy(&raw);
    assert!(
        elapsed < Duration::from_secs(1),
        "early response took {elapsed:?}: {early}"
    );
    assert!(early.starts_with("HTTP/1.1 401"), "{early}");
    assert!(early.ends_with("denied"), "{early}");
    drop(stalled_client);

    let after = request(
        gateway.address(),
        "GET /after HTTP/1.1\r\nHost: test\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(after.starts_with("HTTP/1.1 200"), "{after}");
    assert!(after.ends_with("after"), "{after}");

    peer.await.unwrap();
    assert_eq!(accepts.load(Ordering::SeqCst), 2);
    gateway.stop().await;
}

#[tokio::test]
async fn idempotent_put_replays_partial_body_plus_remaining_stream_after_stale_close() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let backend_port = listener.local_addr().unwrap().port();
    let accepts = Arc::new(AtomicUsize::new(0));
    let accepted = accepts.clone();
    let (partial_seen_tx, partial_seen_rx) = tokio::sync::oneshot::channel();

    let peer = tokio::spawn(async move {
        // Connection 1: serve warmup GET, then read FCGI_PARAMS + first 12 bytes
        // of PUT stdin before closing without any response.
        let (mut stream, _) = listener.accept().await.unwrap();
        accepted.fetch_add(1, Ordering::SeqCst);

        assert_eq!(record(&mut stream).await.0, 1);
        while !record(&mut stream).await.1.is_empty() {}
        assert!(record(&mut stream).await.1.is_empty());
        send(
            &mut stream,
            6,
            b"Content-Type: text/plain\r\nContent-Length: 4\r\n\r\nwarm",
        )
        .await;
        send(&mut stream, 6, b"").await;
        send(&mut stream, 3, &[0; 8]).await;

        assert_eq!(record(&mut stream).await.0, 1);
        let mut params = Vec::new();
        loop {
            let (kind, data) = record(&mut stream).await;
            assert_eq!(kind, 4);
            if data.is_empty() {
                break;
            }
            params.extend(data);
        }
        let env = decode_params(&params);
        assert_eq!(env["REQUEST_METHOD"], "PUT");
        assert_eq!(env["CONTENT_LENGTH"], "32");
        let mut partial_stdin = Vec::new();
        while partial_stdin.len() < 12 {
            let (kind, chunk) = record(&mut stream).await;
            assert_eq!(kind, 5);
            assert!(!chunk.is_empty());
            partial_stdin.extend(chunk);
        }
        assert_eq!(partial_stdin, b"0123456789ab");
        drop(stream);
        partial_seen_tx.send(()).unwrap();

        // Connection 2: receive the transparent retry with captured prefix + live suffix.
        let (mut retry_stream, _) = listener.accept().await.unwrap();
        accepted.fetch_add(1, Ordering::SeqCst);
        assert_eq!(record(&mut retry_stream).await.0, 1);
        let mut retry_params = Vec::new();
        loop {
            let (kind, data) = record(&mut retry_stream).await;
            assert_eq!(kind, 4);
            if data.is_empty() {
                break;
            }
            retry_params.extend(data);
        }
        let retry_env = decode_params(&retry_params);
        assert_eq!(retry_env["REQUEST_METHOD"], "PUT");
        assert_eq!(retry_env["CONTENT_LENGTH"], "32");
        let mut full_stdin = Vec::new();
        loop {
            let (kind, chunk) = record(&mut retry_stream).await;
            assert_eq!(kind, 5);
            if chunk.is_empty() {
                break;
            }
            full_stdin.extend(chunk);
        }
        assert_eq!(full_stdin, b"0123456789abcdefghijklmnopqrstuv");
        send(
            &mut retry_stream,
            6,
            b"Content-Type: text/plain\r\nContent-Length: 9\r\n\r\nstored:32",
        )
        .await;
        send(&mut retry_stream, 6, b"").await;
        send(&mut retry_stream, 3, &[0; 8]).await;
    });

    let mut gateway = Gateway::new("fastcgi-put-partial-replay");
    gateway.registry = gatel_plan::Registry::builder()
        .bundle(gatel_bundle_std::bundle())
        .bundle(gatel_fastcgi::bundle())
        .build()
        .unwrap();
    std::fs::write(gateway.directory.join("index.php"), "<?php").unwrap();
    let port = free_port();
    gateway
        .apply(&format!(
            r#"global {{ http "127.0.0.1:{port}"; }}
site "*" {{ route "/*" {{ fastcgi "localhost:{backend_port}" root="." script="index.php"; }} }}"#
        ))
        .await;

    let warm = request(
        gateway.address(),
        "GET /warm HTTP/1.1\r\nHost: test\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(warm.starts_with("HTTP/1.1 200"), "{warm}");

    let mut client = TcpStream::connect(gateway.address()).await.unwrap();
    client
        .write_all(
            b"PUT /items/1 HTTP/1.1\r\nHost: test\r\nContent-Length: 32\r\nConnection: close\r\n\r\n0123456789ab",
        )
        .await
        .unwrap();
    client.flush().await.unwrap();

    partial_seen_rx.await.unwrap();
    client.write_all(b"cdefghijklmnopqrstuv").await.unwrap();
    client.flush().await.unwrap();

    let mut response = String::new();
    tokio::time::timeout(
        std::time::Duration::from_secs(3),
        client.read_to_string(&mut response),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    assert!(response.ends_with("stored:32"), "{response}");

    peer.await.unwrap();
    assert_eq!(accepts.load(Ordering::SeqCst), 2);
    gateway.stop().await;
}

#[tokio::test]
async fn idle_fastcgi_connection_expires_without_checkout_unblocking_sibling_route_on_single_worker() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let backend_port = listener.local_addr().unwrap().port();
    let accepts = Arc::new(AtomicUsize::new(0));
    let accepted = accepts.clone();

    // Single-worker FastCGI server: processes keep-alive requests on one accepted
    // TCP socket until the gateway actually closes it (EOF), and only then accepts
    // the next connection from the listener queue.
    let peer = tokio::spawn(async move {
        for expected_route in ["/route-a", "/route-b"] {
            let (mut stream, _) = listener.accept().await.unwrap();
            let conn = accepted.fetch_add(1, Ordering::SeqCst) + 1;
            loop {
                let mut prefix = [0u8; 8];
                if stream.read(&mut prefix[..1]).await.unwrap() == 0 {
                    break;
                }
                stream.read_exact(&mut prefix[1..]).await.unwrap();
                assert_eq!(&prefix[..2], &[1, 1]);
                let begin_len = u16::from_be_bytes([prefix[4], prefix[5]]) as usize + prefix[6] as usize;
                let mut begin = vec![0u8; begin_len];
                stream.read_exact(&mut begin).await.unwrap();
                assert_eq!(begin[2], 1, "FCGI_KEEP_CONN must be set");

                let mut params = Vec::new();
                loop {
                    let (kind, data) = record(&mut stream).await;
                    assert_eq!(kind, 4);
                    if data.is_empty() {
                        break;
                    }
                    params.extend(data);
                }
                let env = decode_params(&params);
                assert_eq!(env["REQUEST_URI"], expected_route);
                while !record(&mut stream).await.1.is_empty() {}

                let body = format!("conn={conn}:{expected_route}");
                send(
                    &mut stream,
                    6,
                    format!(
                        "Content-Type: text/plain\r\nContent-Length: {}\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                )
                .await;
                send(&mut stream, 6, b"").await;
                send(&mut stream, 3, &[0; 8]).await;
            }
        }
    });

    let mut gateway = Gateway::new("fastcgi-idle-reaper-multi-route");
    gateway.registry = gatel_plan::Registry::builder()
        .bundle(gatel_bundle_std::bundle())
        .bundle(gatel_fastcgi::bundle())
        .build()
        .unwrap();
    std::fs::write(gateway.directory.join("index.php"), "<?php").unwrap();
    let port = free_port();
    gateway
        .apply(&format!(
            r#"global {{ http "127.0.0.1:{port}"; }}
site "*" {{
    route "/route-a" {{ fastcgi "127.0.0.1:{backend_port}" root="." script="index.php" idle-timeout=1 timeout=4; }}
    route "/route-b" {{ fastcgi "127.0.0.1:{backend_port}" root="." script="index.php" idle-timeout=5 timeout=4; }}
}}"#
        ))
        .await;

    let first = request(
        gateway.address(),
        "GET /route-a HTTP/1.1\r\nHost: test\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(first.starts_with("HTTP/1.1 200"), "{first}");
    assert!(first.ends_with("conn=1:/route-a"), "{first}");

    // `/route-a` receives no further traffic; its 1s idle-timeout reaper must close
    // the parked connection so the single-worker FastCGI backend accepts `/route-b`.
    let second = request(
        gateway.address(),
        "GET /route-b HTTP/1.1\r\nHost: test\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(second.starts_with("HTTP/1.1 200"), "{second}");
    assert!(second.ends_with("conn=2:/route-b"), "{second}");

    gateway.stop().await;
    peer.await.unwrap();
    assert_eq!(accepts.load(Ordering::SeqCst), 2);
}
