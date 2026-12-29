//! Metrics and health, end to end.

mod support;

use support::*;

fn value(scrape: &str, sample: &str) -> Option<f64> {
    scrape
        .lines()
        .find(|line| line.starts_with(sample) && line[sample.len()..].starts_with(' '))
        .and_then(|line| line.rsplit(' ').next())
        .and_then(|value| value.parse().ok())
}

#[tokio::test]
async fn a_request_is_counted_against_the_route_that_served_it() {
    let gateway = Gateway::new("metrics-route");
    let port = free_port();
    gateway
        .apply(&format!(
            r#"
global {{ http "127.0.0.1:{port}" }}
site "*" id="all" {{
    route "/api/*" id="api" {{ respond "api" }}
    route "/metrics" {{ metrics }}
}}
"#
        ))
        .await;

    let address = gateway.address();
    gateway
        .telemetry
        .workers
        .get(gatel_observe::workers::WorkerKind::Probe)
        .starts
        .increment();
    get(address, "/api/one").await;
    get(address, "/api/two").await;

    let scrape = get(address, "/metrics").await;
    assert_eq!(
        value(&scrape, r#"gatel_worker_starts_total{service="probe"}"#),
        Some(1.0)
    );
    assert_eq!(
        value(&scrape, r#"gatel_workers_backoff{service="census"}"#),
        Some(0.0)
    );
    assert!(
        scrape.contains("content-type: text/plain; version=0.0.4"),
        "a scrape must announce the exposition format: {scrape}"
    );
    assert_eq!(
        value(
            &scrape,
            r#"gatel_requests_total{site="all",route="api",class="2xx"}"#
        ),
        Some(2.0),
        "{scrape}"
    );
    assert_eq!(
        value(&scrape, r#"gatel_response_bytes_total{site="all",route="api"}"#),
        Some(6.0),
        "three bytes each: {scrape}"
    );
    assert_eq!(
        value(
            &scrape,
            r#"gatel_request_duration_seconds_count{site="all",route="api"}"#
        ),
        Some(2.0)
    );
    assert_eq!(
        value(&scrape, r#"gatel_requests_in_flight{site="all",route="api"}"#),
        Some(0.0),
        "nothing is still running: {scrape}"
    );
}

#[tokio::test]
async fn a_request_no_route_claimed_does_not_invent_a_series() {
    let gateway = Gateway::new("metrics-unmatched");
    let port = free_port();
    gateway
        .apply(&format!(
            r#"
global {{ http "127.0.0.1:{port}" }}
site "*" {{
    route "/known" {{ respond "here" }}
    route "/metrics" {{ metrics }}
}}
"#
        ))
        .await;

    let address = gateway.address();
    // A path is not a label. Ten different ones must not become ten series.
    for index in 0..10 {
        get(address, &format!("/absent/{index}")).await;
    }

    let scrape = get(address, "/metrics").await;
    assert_eq!(
        value(&scrape, r#"gatel_unmatched_requests_total{listener="http"}"#),
        Some(10.0),
        "{scrape}"
    );
    assert_eq!(
        scrape.matches("gatel_requests_in_flight{").count(),
        2,
        "one series per configured route, and no more: {scrape}"
    );
}

#[tokio::test]
async fn a_reload_does_not_reset_what_a_route_has_counted() {
    let gateway = Gateway::new("metrics-reload");
    let port = free_port();
    let config = |body: &str| {
        format!(
            r#"
global {{ http "127.0.0.1:{port}" }}
site "*" id="all" {{
    route "/api" id="api" {{ respond "{body}" }}
    route "/metrics" {{ metrics }}
}}
"#
        )
    };
    gateway.apply(&config("first")).await;

    let address = gateway.address();
    get(address, "/api").await;
    gateway.apply(&config("second")).await;
    get(address, "/api").await;

    let scrape = get(address, "/metrics").await;
    // A counter that restarted at zero would make every rate over a deploy a
    // lie, which is exactly when someone is watching it.
    assert_eq!(
        value(
            &scrape,
            r#"gatel_requests_total{site="all",route="api",class="2xx"}"#
        ),
        Some(2.0),
        "{scrape}"
    );
    assert_eq!(value(&scrape, "gatel_generation"), Some(2.0), "{scrape}");
}

#[tokio::test]
async fn a_route_a_reload_removed_stops_being_reported() {
    let gateway = Gateway::new("metrics-retain");
    let port = free_port();
    gateway
        .apply(&format!(
            r#"
global {{ http "127.0.0.1:{port}" }}
site "*" {{
    route "/old" id="old" {{ respond "old" }}
    route "/metrics" {{ metrics }}
}}
"#
        ))
        .await;
    let address = gateway.address();
    get(address, "/old").await;
    assert!(get(address, "/metrics").await.contains(r#"route="old""#));

    gateway
        .apply(&format!(
            r#"
global {{ http "127.0.0.1:{port}" }}
site "*" {{
    route "/new" id="new" {{ respond "new" }}
    route "/metrics" {{ metrics }}
}}
"#
        ))
        .await;
    // The harness does the retaining `App::activate` does after a commit.
    gateway.retain_series();

    let scrape = get(address, "/metrics").await;
    assert!(
        !scrape.contains(r#"route="old""#),
        "a deleted route must not sit at a value that will never change: {scrape}"
    );
    assert!(scrape.contains(r#"route="new""#), "{scrape}");
}

#[tokio::test]
async fn readiness_answers_once_a_generation_is_serving() {
    let gateway = Gateway::new("readiness");
    let port = free_port();
    gateway
        .apply(&format!(
            r#"
global {{ http "127.0.0.1:{port}" }}
site "*" {{
    route "/readyz" {{ health "ready" }}
    route "/healthz" {{ health "live" }}
}}
"#
        ))
        .await;

    let address = gateway.address();
    let ready = get(address, "/readyz").await;
    assert!(ready.starts_with("HTTP/1.1 200"), "{ready}");
    assert!(ready.contains("cache-control: no-store"), "{ready}");
    assert!(ready.ends_with("ready\n"), "{ready}");

    let live = get(address, "/healthz").await;
    assert!(live.starts_with("HTTP/1.1 200"), "{live}");
    assert!(live.ends_with("alive\n"), "{live}");
}

#[tokio::test]
async fn a_refused_reload_degrades_readiness_without_removing_the_instance() {
    let gateway = Gateway::new("readiness-degraded");
    let port = free_port();
    gateway
        .apply(&format!(
            r#"
global {{ http "127.0.0.1:{port}" }}
site "*" {{ route "/readyz" {{ health "ready" }} }}
"#
        ))
        .await;
    let address = gateway.address();

    let outcome = gateway
        .apply(&format!(
            r#"
global {{ http "127.0.0.1:{port}" }}
site "*" {{ route "/readyz" {{ health "ready"
    nonsense
}} }}
"#
        ))
        .await;
    assert!(matches!(outcome, gatel_plan::Outcome::Rejected(_)), "{outcome:?}");

    let ready = get(address, "/readyz").await;
    // Every replica reads the same file. Failing readiness here would turn one
    // bad edit into a total outage while each replica is still serving.
    assert!(ready.starts_with("HTTP/1.1 200"), "{ready}");
    assert!(ready.contains("degraded\n"), "{ready}");
    assert!(
        ready.contains("failed reload"),
        "the reason has to be visible: {ready}"
    );
}

#[tokio::test]
async fn metrics_obey_the_guards_written_on_their_route() {
    let gateway = Gateway::new("metrics-guarded");
    let port = free_port();
    gateway
        .apply(&format!(
            r#"
global {{ http "127.0.0.1:{port}" }}
site "*" {{
    route "/metrics" {{
        ip-filter allow="10.0.0.0/8"
        metrics
    }}
}}
"#
        ))
        .await;

    // Nothing about a metrics route is exempt from the rest of the
    // configuration, which is why it is a route and not an admin port.
    let refused = get(gateway.address(), "/metrics").await;
    assert!(refused.starts_with("HTTP/1.1 403"), "{refused}");
}

#[tokio::test]
async fn an_access_log_writes_the_common_log_format_to_a_file() {
    let gateway = Gateway::new("access-log-file");
    let port = free_port();
    gateway
        .apply(&format!(
            r#"
global {{ http "127.0.0.1:{port}" }}
site "*" id="all" {{
    access-log format="clf" output="file:access.log"
    route "/hello" id="hello" {{ respond "hi\n" }}
}}
"#
        ))
        .await;

    get(gateway.address(), "/hello").await;

    let path = gateway.directory.join("access.log");
    let line = read_eventually(&path).await;
    // `client - - [date] "GET /hello HTTP/1.1" 200 3`
    assert!(line.contains(r#""GET /hello HTTP/1.1" 200 3"#), "{line}");
    assert!(line.starts_with("127.0.0.1 - - ["), "{line}");
}

#[tokio::test]
async fn an_access_log_file_that_cannot_be_opened_stops_the_reload() {
    let gateway = Gateway::new("access-log-refuse");
    let port = free_port();
    let good = format!(
        r#"
global {{ http "127.0.0.1:{port}" }}
site "*" id="all" {{ route "/" id="root" {{ respond "ok\n" }} }}
"#
    );
    gateway.apply(&good).await;

    // The path names the configuration directory, which cannot be appended to.
    let outcome = gateway
        .apply(&format!(
            r#"
global {{ http "127.0.0.1:{port}" }}
site "*" id="all" {{
    access-log output="file:."
    route "/" id="root" {{ respond "ok\n" }}
}}
"#
        ))
        .await;
    assert!(
        matches!(outcome, gatel_plan::Outcome::PrepareFailed(_)),
        "opening the file belongs to prepare, not to the first request: {outcome:?}"
    );
    // The previous generation is untouched.
    assert!(get(gateway.address(), "/").await.contains("ok"));
}

/// The writer flushes on a timer, so a test reads the file when it is there
/// rather than guessing how long that takes.
async fn read_eventually(path: &std::path::Path) -> String {
    for _ in 0..60 {
        if let Ok(text) = std::fs::read_to_string(path)
            && !text.is_empty()
        {
            return text;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("nothing was written to {}", path.display());
}

#[tokio::test]
async fn a_request_to_an_unknown_path_still_gets_a_log_line() {
    let gateway = Gateway::new("access-log-unmatched");
    let port = free_port();
    gateway
        .apply(&format!(
            r#"
global {{ http "127.0.0.1:{port}" }}
site "*" id="all" {{
    access-log format="clf" output="file:access.log"
    route "/known" id="known" {{ respond "hi\n" }}
}}
"#
        ))
        .await;

    get(gateway.address(), "/nowhere").await;

    // The requests worth seeing are exactly the ones that matched nothing, so
    // a site's access log covers them even though no route claimed them.
    let line = read_eventually(&gateway.directory.join("access.log")).await;
    assert!(line.contains(r#""GET /nowhere HTTP/1.1" 404"#), "{line}");
}

#[tokio::test]
async fn request_id_appears_in_the_access_log_line() {
    let gateway = Gateway::new("access-log-request-id");
    let port = free_port();
    gateway
        .apply(&format!(
            r#"
global {{ http "127.0.0.1:{port}" }}
site "*" id="all" {{
    request-id
    access-log format="json" output="file:access.log"
    route "/hello" id="hello" {{ respond "hi\n" }}
}}
"#
        ))
        .await;

    let response = get(gateway.address(), "/hello").await;
    let id = response
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("x-request-id").then_some(value.trim())
        })
        .expect("response carries x-request-id")
        .to_string();

    let line = read_eventually(&gateway.directory.join("access.log")).await;
    assert!(
        line.contains(&format!(r#""request_id":"{id}""#)),
        "access log must include the request id `{id}`, got: {line}"
    );
    gateway.stop().await;
}

#[tokio::test]
async fn local_queue_timeouts_do_not_eject_healthy_endpoints() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        let gateway = Gateway::new("metrics-queue");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let backend = listener.local_addr().unwrap();
        let port = gateway.reserve_http_port();
        let config = format!(
            r#"
global {{ http "127.0.0.1:{port}" }}
upstream "api" {{
    endpoint "{backend}"
    pool max-per-endpoint=1 max-idle-per-endpoint=1
    timeouts queue="40ms"
    passive-health max-fails=1
}}
site "*" {{
    route "/api" {{ proxy upstream="api" }}
    route "/metrics" {{ metrics }}
}}
"#
        );
        let outcome = gateway.apply(&config).await;
        assert!(
            matches!(outcome, gatel_plan::Outcome::Started { .. }),
            "{outcome:?}"
        );
        let addr = gateway.address();
        let first = tokio::spawn(async move { get(addr, "/api").await });
        let (mut peer, _) = listener.accept().await.unwrap();
        let mut buf = [0; 2048];
        assert!(peer.read(&mut buf).await.unwrap() > 0);
        for _ in 0..2 {
            let refused = get(addr, "/api").await;
            assert!(refused.contains("backend at capacity"), "{refused}");
        }
        peer.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
            .await
            .unwrap();
        assert!(first.await.unwrap().ends_with("ok"));
        let scrape = get(addr, "/metrics").await;
        for (metric, count) in [
            ("queue_timeout_total", 2.),
            ("queue_time_seconds_count", 3.),
            ("lease_time_seconds_count", 1.),
            ("head_time_seconds_count", 1.),
        ] {
            let label = format!("gatel_upstream_{metric}{{upstream=\"api\"}}");
            assert_eq!(value(&scrape, &label), Some(count), "{label}");
        }
        gateway.stop().await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn truncated_or_abandoned_streaming_responses_increment_abandoned_responses_total() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        let gateway = Gateway::new("metrics-abandoned-stream");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let backend = listener.local_addr().unwrap();
        let port = gateway.reserve_http_port();
        let (head_seen_tx, head_seen_rx) = tokio::sync::oneshot::channel();
        let (client_seen_tx, client_seen_rx) = tokio::sync::oneshot::channel::<()>();
        let (_hold_tx, hold_rx) = tokio::sync::oneshot::channel::<()>();

        tokio::spawn(async move {
            let mut buf = [0u8; 2048];

            // 1. Clean chunked response (`is_end_stream` reached normally).
            let (mut ok_peer, _) = listener.accept().await.unwrap();
            let _ = ok_peer.read(&mut buf).await;
            ok_peer
                .write_all(
                    b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n5\r\nhello\r\n0\r\n\r\n",
                )
                .await
                .unwrap();
            drop(ok_peer);

            // 2. Truncated chunked response: wait until client read the head + first
            //    chunk, then close upstream without the terminating `0\r\n\r\n`.
            let (mut bad_peer, _) = listener.accept().await.unwrap();
            let _ = bad_peer.read(&mut buf).await;
            bad_peer
                .write_all(
                    b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n5\r\nhello\r\n",
                )
                .await
                .unwrap();
            bad_peer.flush().await.unwrap();
            head_seen_rx.await.unwrap();
            drop(bad_peer);

            // 3. Client disconnects mid-stream while upstream holds the body open.
            let (mut held_peer, _) = listener.accept().await.unwrap();
            let _ = held_peer.read(&mut buf).await;
            held_peer
                .write_all(
                    b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n5\r\nstart\r\n",
                )
                .await
                .unwrap();
            held_peer.flush().await.unwrap();
            let _ = client_seen_rx.await;
            let _ = hold_rx.await;
        });

        gateway
            .apply(&format!(
                r#"
global {{ http "127.0.0.1:{port}" }}
site "*" id="all" {{
    route "/stream" id="stream" {{ proxy "{backend}" }}
    route "/metrics" {{ metrics }}
}}
"#
            ))
            .await;

        let addr = gateway.address();
        let ok = get(addr, "/stream").await;
        assert!(ok.contains("hello"), "{ok}");

        let scrape_after_ok = get(addr, "/metrics").await;
        assert_eq!(
            value(
                &scrape_after_ok,
                r#"gatel_abandoned_responses_total{site="all",route="stream"}"#
            ),
            Some(0.0),
            "clean end-of-stream must not count as abandoned:\n{scrape_after_ok}"
        );

        // Request 2: read until first chunk arrives, then let upstream close mid-body.
        let mut client2 = tokio::net::TcpStream::connect(addr).await.unwrap();
        client2
            .write_all(b"GET /stream HTTP/1.1\r\nHost: example.com\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut seen = Vec::new();
        while !String::from_utf8_lossy(&seen).contains("hello") {
            seen.push(client2.read_u8().await.unwrap());
        }
        head_seen_tx.send(()).unwrap();
        let mut tail = Vec::new();
        let _ = client2.read_to_end(&mut tail).await;
        drop(client2);

        // Request 3: client aborts mid-stream after receiving first chunk.
        let mut client3 = tokio::net::TcpStream::connect(addr).await.unwrap();
        client3
            .write_all(b"GET /stream HTTP/1.1\r\nHost: example.com\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        seen.clear();
        while !String::from_utf8_lossy(&seen).contains("start") {
            seen.push(client3.read_u8().await.unwrap());
        }
        client_seen_tx.send(()).unwrap();
        socket2::SockRef::from(&client3)
            .set_linger(Some(std::time::Duration::ZERO))
            .unwrap();
        drop(client3);

        // Wait briefly for Hyper to observe the client socket reset and drop MeasuredBody.
        let mut abandoned = None;
        for _ in 0..40 {
            let scrape = get(addr, "/metrics").await;
            abandoned = value(
                &scrape,
                r#"gatel_abandoned_responses_total{site="all",route="stream"}"#,
            );
            if abandoned == Some(2.0) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert_eq!(abandoned, Some(2.0));
        gateway.stop().await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn w3c_traceparent_is_validated_preserved_sanitized_and_regenerated() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        let gateway = Gateway::new("w3c-traceparent");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let backend = listener.local_addr().unwrap();
        let port = gateway.reserve_http_port();

        // Echo upstream-observed `traceparent` and `tracestate` in response body.
        tokio::spawn(async move {
            loop {
                let Ok((mut peer, _)) = listener.accept().await else {
                    return;
                };
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    loop {
                        let Ok(n) = peer.read(&mut buf).await else {
                            return;
                        };
                        if n == 0 {
                            return;
                        }
                        let text = String::from_utf8_lossy(&buf[..n]);
                        let find = |name: &str| -> String {
                            text.lines()
                                .find_map(|line| {
                                    let (k, v) = line.split_once(':')?;
                                    k.eq_ignore_ascii_case(name).then(|| v.trim().to_string())
                                })
                                .unwrap_or_else(|| "none".to_string())
                        };
                        let body = format!("tp={};ts={}", find("traceparent"), find("tracestate"));
                        let reply = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                            body.len()
                        );
                        if peer.write_all(reply.as_bytes()).await.is_err() {
                            return;
                        }
                    }
                });
            }
        });

        gateway
            .apply(&format!(
                r#"
global {{ http "127.0.0.1:{port}" }}
site "*" {{
    route "/default" {{
        request-id
        proxy "{backend}"
    }}
    route "/untrusted" {{
        request-id traceparent=#true
        proxy "{backend}"
    }}
    route "/trusted" {{
        request-id traceparent=#true trust-client=#true
        proxy "{backend}"
    }}
}}
"#
            ))
            .await;

        let addr = gateway.address();
        let valid = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
        let zero_trace = "00-00000000000000000000000000000000-00f067aa0ba902b7-01";

        // 1. Default `request-id`: valid `traceparent` passes through; malformed is stripped.
        let pass = request(
            addr,
            &format!(
                "GET /default HTTP/1.1\r\nHost: example.com\r\ntraceparent: {valid}\r\ntracestate: vendor=1\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert!(pass.ends_with(&format!("tp={valid};ts=vendor=1")), "{pass}");

        let sanitized = request(
            addr,
            &format!(
                "GET /default HTTP/1.1\r\nHost: example.com\r\ntraceparent: {zero_trace}\r\ntracestate: vendor=1\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert!(
            sanitized.ends_with("tp=none;ts=none"),
            "malformed traceparent and orphaned tracestate must be stripped: {sanitized}"
        );

        // 2. `traceparent=#true` (`trust-client=#false`): untrusted client header is regenerated.
        let replaced = request(
            addr,
            &format!(
                "GET /untrusted HTTP/1.1\r\nHost: example.com\r\ntraceparent: {valid}\r\ntracestate: vendor=1\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        let body = replaced.split_once("\r\n\r\n").unwrap().1;
        let generated_tp = body.strip_prefix("tp=").unwrap().split(';').next().unwrap();
        assert_ne!(generated_tp, valid);
        assert!(gatel_bundle_std::request_id::is_valid_traceparent(generated_tp));
        assert!(body.ends_with(";ts=none"), "{body}");

        // 3. `traceparent=#true trust-client=#true`: valid preserved, malformed regenerated.
        let preserved = request(
            addr,
            &format!(
                "GET /trusted HTTP/1.1\r\nHost: example.com\r\ntraceparent: {valid}\r\ntracestate: vendor=1\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert!(
            preserved.ends_with(&format!("tp={valid};ts=vendor=1")),
            "{preserved}"
        );

        let regenerated = request(
            addr,
            &format!(
                "GET /trusted HTTP/1.1\r\nHost: example.com\r\ntraceparent: {zero_trace}\r\ntracestate: vendor=1\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        let regen_body = regenerated.split_once("\r\n\r\n").unwrap().1;
        let regen_tp = regen_body
            .strip_prefix("tp=")
            .unwrap()
            .split(';')
            .next()
            .unwrap();
        assert!(gatel_bundle_std::request_id::is_valid_traceparent(regen_tp));
        assert!(regen_body.ends_with(";ts=none"), "{regen_body}");

        gateway.stop().await;
    })
    .await
    .unwrap();
}
