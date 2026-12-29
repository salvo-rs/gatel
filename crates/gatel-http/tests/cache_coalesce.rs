//! Opt-in cold-miss request coalescing (`cache coalesce=#true`).

mod support;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use support::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

async fn read_head(stream: &mut TcpStream) -> String {
    let mut bytes = Vec::new();
    while !bytes.ends_with(b"\r\n\r\n") {
        assert!(bytes.len() < 8192);
        bytes.push(stream.read_u8().await.unwrap());
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

#[tokio::test]
async fn concurrent_cold_misses_coalesce_to_one_origin_fetch_for_get_and_head() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let gateway = Gateway::new("cache-coalesce-burst");
        let port = gateway.reserve_http_port();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let backend = listener.local_addr().unwrap();
        let reached = Arc::new(AtomicUsize::new(0));
        let reached_origin = Arc::clone(&reached);
        let (leader_arrived_tx, leader_arrived_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();

        let origin = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let head = read_head(&mut stream).await;
            assert!(head.starts_with("GET /report "), "{head}");
            let seen = reached_origin.fetch_add(1, Ordering::SeqCst) + 1;
            leader_arrived_tx.send(()).unwrap();
            release_rx.await.unwrap();
            let body = format!("visit {seen}");
            let reply = format!(
                "HTTP/1.1 200 OK\r\nCache-Control: max-age=300\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(reply.as_bytes()).await.unwrap();
        });

        gateway
            .apply(&format!(
                r#"
global {{ http "127.0.0.1:{port}" }}
site "*" {{
    route "/*" {{
        cache coalesce=#true coalesce-timeout="5s"
        proxy "{backend}"
    }}
}}
"#
            ))
            .await;

        let address = gateway.address();
        let leader = tokio::spawn(async move { get(address, "/report").await });
        leader_arrived_rx.await.unwrap();

        let mut get_followers = Vec::new();
        for _ in 0..8 {
            get_followers.push(tokio::spawn(async move { get(address, "/report").await }));
        }
        let mut head_followers = Vec::new();
        for _ in 0..4 {
            head_followers.push(tokio::spawn(async move {
                request(
                    address,
                    "HEAD /report HTTP/1.1\r\nHost: example.com\r\nConnection: close\r\n\r\n",
                )
                .await
            }));
        }

        // Give followers a brief moment to park behind the in-flight leader.
        tokio::time::sleep(Duration::from_millis(40)).await;
        release_tx.send(()).unwrap();

        let leader_res = leader.await.unwrap();
        assert!(leader_res.ends_with("visit 1"), "{leader_res}");
        assert!(
            leader_res
                .to_ascii_lowercase()
                .contains("cache-status: gatel; fwd=miss; stored"),
            "{leader_res}"
        );

        for task in get_followers {
            let res = task.await.unwrap();
            assert!(res.ends_with("visit 1"), "{res}");
            let lower = res.to_ascii_lowercase();
            assert!(lower.contains("cache-status: gatel; hit;"), "{res}");
            assert!(lower.contains("collapsed"), "{res}");
        }
        for task in head_followers {
            let res = task.await.unwrap();
            let lower = res.to_ascii_lowercase();
            assert!(lower.starts_with("http/1.1 200"), "{res}");
            assert!(lower.contains("cache-status: gatel; hit;"), "{res}");
            assert!(lower.contains("collapsed"), "{res}");
            assert!(lower.contains("content-length: 7"), "{res}");
            assert!(res.ends_with("\r\n\r\n"), "HEAD must carry no body: {res}");
        }
        origin.await.unwrap();
        assert_eq!(reached.load(Ordering::SeqCst), 1);
        gateway.stop().await;
    })
    .await
    .expect("coalesce burst test timed out");
}

#[tokio::test]
async fn vary_mismatch_and_uncacheable_leader_fall_through_to_origin() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let gateway = Gateway::new("cache-coalesce-vary");
        let port = gateway.reserve_http_port();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let backend = listener.local_addr().unwrap();
        let reached = Arc::new(AtomicUsize::new(0));
        let reached_origin = Arc::clone(&reached);
        let (first_tx, first_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();

        tokio::spawn(async move {
            let mut first_signal = Some(first_tx);
            let mut first_wait = Some(release_rx);
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let head = read_head(&mut stream).await;
                let seen = reached_origin.fetch_add(1, Ordering::SeqCst) + 1;
                if let Some(tx) = first_signal.take() {
                    let _ = tx.send(());
                }
                if let Some(rx) = first_wait.take() {
                    let _ = rx.await;
                }
                let lower = head.to_ascii_lowercase();
                let reply = if head.starts_with("GET /private ") {
                    format!(
                        "HTTP/1.1 200 OK\r\nCache-Control: no-store\r\nContent-Length: 7\r\nConnection: close\r\n\r\npriv-{seen:02}"
                    )
                } else {
                    let lang = if lower.contains("accept-language: fr") {
                        "fr"
                    } else {
                        "en"
                    };
                    let body = format!("{lang}-{seen}");
                    format!(
                        "HTTP/1.1 200 OK\r\nCache-Control: max-age=300\r\nVary: Accept-Language\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                };
                let _ = stream.write_all(reply.as_bytes()).await;
            }
        });

        gateway
            .apply(&format!(
                r#"
global {{ http "127.0.0.1:{port}" }}
site "*" {{
    route "/*" {{
        cache coalesce=#true
        proxy "{backend}"
    }}
}}
"#
            ))
            .await;

        let address = gateway.address();
        let ask = move |path: &'static str, lang: &'static str| {
            tokio::spawn(async move {
                request(
                    address,
                    &format!(
                        "GET {path} HTTP/1.1\r\nHost: example.com\r\nAccept-Language: {lang}\r\nConnection: close\r\n\r\n"
                    ),
                )
                .await
            })
        };

        let leader_en = ask("/localized", "en");
        first_rx.await.unwrap();
        let follower_en = ask("/localized", "en");
        let follower_fr = ask("/localized", "fr");
        tokio::time::sleep(Duration::from_millis(40)).await;
        release_tx.send(()).unwrap();

        assert!(leader_en.await.unwrap().ends_with("en-1"));
        let en_hit = follower_en.await.unwrap();
        assert!(en_hit.ends_with("en-1") && en_hit.contains("hit;"), "{en_hit}");
        let fr_miss = follower_fr.await.unwrap();
        assert!(fr_miss.ends_with("fr-2"), "Vary mismatch must fetch fr: {fr_miss}");
        assert_eq!(reached.load(Ordering::SeqCst), 2);

        // Uncacheable leader (`no-store`) must let followers fall through cleanly.
        let p1 = ask("/private", "en");
        let p2 = ask("/private", "en");
        let (r1, r2) = (p1.await.unwrap(), p2.await.unwrap());
        assert!(r1.contains("priv-") && r2.contains("priv-"));
        assert_ne!(r1, r2, "uncacheable responses must not be shared");
        assert_eq!(reached.load(Ordering::SeqCst), 4);
        gateway.stop().await;
    })
    .await
    .expect("Vary/uncacheable coalesce test timed out");
}

#[tokio::test]
async fn leader_disconnect_and_coalesce_timeout_release_followers_promptly() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let gateway = Gateway::new("cache-coalesce-cancel-timeout");
        let port = gateway.reserve_http_port();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let backend = listener.local_addr().unwrap();
        let (leader_seen_tx, leader_seen_rx) = tokio::sync::oneshot::channel();
        let (leader_closed_tx, leader_closed_rx) = tokio::sync::oneshot::channel();

        tokio::spawn(async move {
            // 1. First request `/abort`: leader disconnects mid-body; second origin
            //    accept serves the follower that fell through.
            let (mut aborted, _) = listener.accept().await.unwrap();
            let _ = read_head(&mut aborted).await;
            aborted
                .write_all(b"HTTP/1.1 200 OK\r\nCache-Control: max-age=300\r\nContent-Length: 1000\r\nConnection: close\r\n\r\npart")
                .await
                .unwrap();
            leader_seen_tx.send(()).unwrap();
            let _ = aborted.read_u8().await;
            leader_closed_tx.send(()).unwrap();
            drop(aborted);

            let (mut recovered, _) = listener.accept().await.unwrap();
            let _ = read_head(&mut recovered).await;
            recovered
                .write_all(b"HTTP/1.1 200 OK\r\nCache-Control: max-age=300\r\nContent-Length: 9\r\nConnection: close\r\n\r\nrecovered")
                .await
                .unwrap();

            // 2. `/slow`: leader stalls longer than `coalesce-timeout="60ms"`,
            //    so the follower times out waiting and fetches directly.
            let (mut slow_leader, _) = listener.accept().await.unwrap();
            let _ = read_head(&mut slow_leader).await;
            let (mut fast_follower, _) = listener.accept().await.unwrap();
            let _ = read_head(&mut fast_follower).await;
            fast_follower
                .write_all(b"HTTP/1.1 200 OK\r\nCache-Control: max-age=300\r\nContent-Length: 8\r\nConnection: close\r\n\r\nfallback")
                .await
                .unwrap();
            slow_leader
                .write_all(b"HTTP/1.1 200 OK\r\nCache-Control: max-age=300\r\nContent-Length: 4\r\nConnection: close\r\n\r\nslow")
                .await
                .unwrap();
        });

        gateway
            .apply(&format!(
                r#"
global {{ http "127.0.0.1:{port}" }}
site "*" {{
    route "/abort" {{
        cache coalesce=#true coalesce-timeout="5s"
        proxy "{backend}"
    }}
    route "/slow" {{
        timeout "2s"
        cache coalesce=#true coalesce-timeout="60ms"
        proxy "{backend}"
    }}
}}
"#
            ))
            .await;

        let address = gateway.address();
        let mut raw_leader = TcpStream::connect(address).await.unwrap();
        raw_leader
            .write_all(b"GET /abort HTTP/1.1\r\nHost: example.com\r\n\r\n")
            .await
            .unwrap();
        leader_seen_rx.await.unwrap();

        let follower = tokio::spawn(async move { get(address, "/abort").await });
        tokio::time::sleep(Duration::from_millis(30)).await;
        socket2::SockRef::from(&raw_leader)
            .set_linger(Some(Duration::ZERO))
            .unwrap();
        drop(raw_leader);
        leader_closed_rx.await.unwrap();

        let recovered = follower.await.unwrap();
        assert!(recovered.ends_with("recovered"), "{recovered}");

        let slow_task = tokio::spawn(async move { get(address, "/slow").await });
        tokio::time::sleep(Duration::from_millis(20)).await;
        let fallback = get(address, "/slow").await;
        assert!(fallback.ends_with("fallback"), "{fallback}");
        let slow_done = slow_task.await.unwrap();
        assert!(slow_done.ends_with("slow"), "{slow_done}");
        gateway.stop().await;
    })
    .await
    .expect("leader disconnect & timeout coalesce test timed out");
}

#[tokio::test]
async fn route_deadline_and_mid_flight_write_invalidation_govern_coalesced_followers() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let gateway = Gateway::new("cache-coalesce-budget-and-invalidate");
        let port = gateway.reserve_http_port();
        let hung_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let hung_backend = hung_listener.local_addr().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let backend = listener.local_addr().unwrap();
        let (get1_tx, get1_rx) = tokio::sync::oneshot::channel();
        let (release_old_tx, release_old_rx) = tokio::sync::oneshot::channel();

        // Keep accepted sockets open without replying so route `timeout "90ms"`
        // governs both the leader and any follower that falls through.
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((socket, _)) = hung_listener.accept().await {
                held.push(socket);
            }
        });

        tokio::spawn(async move {
            // `/item`: leader GET starts -> POST arrives and succeeds -> old GET
            // completes (`fill-rejected`), follower falls through to fetch `"post-write"`.
            let (mut old_get, _) = listener.accept().await.unwrap();
            assert!(read_head(&mut old_get).await.starts_with("GET /item "));
            get1_tx.send(()).unwrap();

            let (mut post, _) = listener.accept().await.unwrap();
            assert!(read_head(&mut post).await.starts_with("POST /item "));
            post.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await
                .unwrap();
            drop(post);

            // Follower wakes upon POST invalidation and fetches fresh representation.
            let (mut fresh_get, _) = listener.accept().await.unwrap();
            assert!(read_head(&mut fresh_get).await.starts_with("GET /item "));
            fresh_get
                .write_all(b"HTTP/1.1 200 OK\r\nCache-Control: max-age=300\r\nContent-Length: 10\r\nConnection: close\r\n\r\npost-write")
                .await
                .unwrap();
            drop(fresh_get);

            release_old_rx.await.unwrap();
            old_get
                .write_all(b"HTTP/1.1 200 OK\r\nCache-Control: max-age=300\r\nContent-Length: 9\r\nConnection: close\r\n\r\npre-write")
                .await
                .unwrap();
        });

        gateway
            .apply(&format!(
                r#"
global {{ http "127.0.0.1:{port}" }}
site "*" {{
    route "/deadline" {{
        timeout "90ms"
        cache coalesce=#true coalesce-timeout="5s"
        proxy "{hung_backend}"
    }}
    route "/item" {{
        cache coalesce=#true coalesce-timeout="5s"
        proxy "{backend}"
    }}
}}
"#
            ))
            .await;

        let addr = gateway.address();
        let started = std::time::Instant::now();
        let d1 = tokio::spawn(async move { get(addr, "/deadline").await });
        tokio::time::sleep(Duration::from_millis(15)).await;
        let d2 = tokio::spawn(async move { get(addr, "/deadline").await });
        let (r1, r2) = (d1.await.unwrap(), d2.await.unwrap());
        assert!(r1.starts_with("HTTP/1.1 504"), "{r1}");
        assert!(r2.starts_with("HTTP/1.1 504"), "{r2}");
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "follower must respect remaining route deadline rather than 5s coalesce-timeout"
        );

        let leader = tokio::spawn(async move { get(addr, "/item").await });
        get1_rx.await.unwrap();
        let follower = tokio::spawn(async move { get(addr, "/item").await });
        tokio::time::sleep(Duration::from_millis(25)).await;

        let write_res = request(
            addr,
            "POST /item HTTP/1.1\r\nHost: example.com\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert!(write_res.starts_with("HTTP/1.1 200"), "{write_res}");

        let follower_res = follower.await.unwrap();
        assert!(follower_res.ends_with("post-write"), "{follower_res}");

        release_old_tx.send(()).unwrap();
        let leader_res = leader.await.unwrap();
        assert!(leader_res.contains("detail=fill-rejected"), "{leader_res}");

        let cached = get(addr, "/item").await;
        assert!(cached.ends_with("post-write") && cached.contains("hit;"), "{cached}");
        gateway.stop().await;
    })
    .await
    .expect("route deadline & mid-flight invalidation coalesce test timed out");
}
