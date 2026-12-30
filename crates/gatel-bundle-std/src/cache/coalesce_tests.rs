//! End-to-end `CacheHandler` tests for per-shard coalescer key budgets,
//! concurrent origin forwarding on key-budget bypass, cancellation, and
//! mid-flight invalidation with re-elected leaders.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use tokio::sync::{Barrier, Notify, oneshot};

use super::*;

fn request_context() -> Depot {
    let mut depot = Depot::new();
    let mut context = gatel_plugin_runtime::RequestContext::new(None, false);
    context.matched = Some(
        gatel_plugin_runtime::RequestMatch {
            site: "example.com".to_owned(),
            route: None,
            execution: gatel_plugin_runtime::ExecutionIdentity(gatel_model::Hasher::new().finish()),
        }
        .into(),
    );
    context.install(&mut depot);
    depot
}

fn handler(store: &Arc<Store>) -> Arc<CacheHandler> {
    Arc::new(CacheHandler {
        store: Arc::clone(store),
        max_entry: 64 * 1024,
        default_ttl: None,
        coalesce: true,
        coalesce_timeout: Duration::from_secs(5),
    })
}

async fn send(
    cache: Arc<CacheHandler>,
    origin: Arc<dyn Handler>,
    method: http::Method,
    path: &str,
) -> Response {
    let mut request = Request::default();
    *request.method_mut() = method;
    *request.uri_mut() = format!("http://example.com{path}").parse().unwrap();
    let mut depot = request_context();
    let mut response = Response::new();
    let mut ctrl = FlowCtrl::new(vec![cache, origin]);
    ctrl.call_next(&mut request, &mut depot, &mut response).await;
    response
}

fn body_string(response: &mut Response) -> String {
    match std::mem::take(response.body_mut()) {
        ResBody::Once(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        ResBody::None => String::new(),
        other => panic!("unexpected response body variant: {other:?}"),
    }
}

fn cache_status(response: &Response) -> &str {
    response.headers()["cache-status"].to_str().unwrap()
}

/// Find `count` distinct paths whose `Store` shard index matches `target_shard`.
fn same_shard_paths(
    cache: &CacheHandler,
    store: &Store,
    target_shard: usize,
    prefix: &str,
    count: usize,
) -> Vec<String> {
    let depot = request_context();
    let mut found = Vec::with_capacity(count);
    let mut seq = 0usize;
    while found.len() < count {
        let candidate = format!("{prefix}-{seq}");
        seq += 1;
        let mut req = Request::default();
        *req.uri_mut() = format!("http://example.com{candidate}").parse().unwrap();
        let key = cache.key(&req, &depot).unwrap();
        if store.index(&key) == target_shard {
            found.push(candidate);
        }
    }
    found
}

struct FloodOrigin {
    counts: Mutex<HashMap<String, usize>>,
    gated_arrivals: Mutex<HashMap<String, oneshot::Sender<()>>>,
    release_gated: Notify,
    bypass_barrier: Barrier,
    active_bypass: AtomicUsize,
    peak_bypass: AtomicUsize,
}

#[async_trait]
impl Handler for FloodOrigin {
    async fn handle(&self, request: &mut Request, _: &mut Depot, response: &mut Response, _: &mut FlowCtrl) {
        let path = request.uri().path().to_owned();
        let visit = {
            let mut counts = self.counts.lock().unwrap();
            let entry = counts.entry(path.clone()).or_insert(0);
            *entry += 1;
            *entry
        };

        let gated = self.gated_arrivals.lock().unwrap().remove(&path);
        if let Some(arrived) = gated {
            let _ = arrived.send(());
            self.release_gated.notified().await;
        } else if path.starts_with("/bypass-") {
            let concurrent = self.active_bypass.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak_bypass.fetch_max(concurrent, Ordering::SeqCst);
            // All bypassed cold-miss requests must reach the origin concurrently
            // while the coalescer shard table is saturated.
            self.bypass_barrier.wait().await;
            self.active_bypass.fetch_sub(1, Ordering::SeqCst);
        }

        response.status_code(StatusCode::OK);
        response
            .headers_mut()
            .insert("cache-control", "max-age=300".parse().unwrap());
        let payload = format!("{path}#{visit}");
        *response.body_mut() = ResBody::Once(Bytes::from(payload));
    }
}

#[tokio::test]
async fn key_budget_bypass_forwards_concurrently_to_origin_while_hot_key_collapses() {
    tokio::time::timeout(Duration::from_secs(10), async {
        const SHARD_CAP: usize = 2;
        const BYPASS_CONCURRENCY: usize = 6;

        let store = Arc::new(Store::with_coalesce_max_keys_per_shard(1024 * 1024, SHARD_CAP));
        let cache = handler(&store);

        let depot = request_context();
        let mut hot_req = Request::default();
        *hot_req.uri_mut() = "http://example.com/hot".parse().unwrap();
        let hot_key = cache.key(&hot_req, &depot).unwrap();
        let target_shard = store.index(&hot_key);

        let pinned_path = same_shard_paths(&cache, &store, target_shard, "/pinned", 1)
            .pop()
            .unwrap();
        let bypass_paths = same_shard_paths(&cache, &store, target_shard, "/bypass", BYPASS_CONCURRENCY);

        let (hot_arrived_tx, hot_arrived_rx) = oneshot::channel();
        let (pinned_arrived_tx, pinned_arrived_rx) = oneshot::channel();
        let mut gated = HashMap::new();
        gated.insert("/hot".to_owned(), hot_arrived_tx);
        gated.insert(pinned_path.clone(), pinned_arrived_tx);

        let origin = Arc::new(FloodOrigin {
            counts: Mutex::new(HashMap::new()),
            gated_arrivals: Mutex::new(gated),
            release_gated: Notify::new(),
            bypass_barrier: Barrier::new(BYPASS_CONCURRENCY),
            active_bypass: AtomicUsize::new(0),
            peak_bypass: AtomicUsize::new(0),
        });

        // 1. Saturate `target_shard`'s active-key budget (`2 / 2`) with `/hot` and `pinned_path`.
        let hot_leader = tokio::spawn({
            let cache = Arc::clone(&cache);
            let origin: Arc<dyn Handler> = origin.clone();
            async move { send(cache, origin, http::Method::GET, "/hot").await }
        });
        let pinned_leader = tokio::spawn({
            let cache = Arc::clone(&cache);
            let origin: Arc<dyn Handler> = origin.clone();
            let path = pinned_path.clone();
            async move { send(cache, origin, http::Method::GET, &path).await }
        });
        hot_arrived_rx.await.unwrap();
        pinned_arrived_rx.await.unwrap();

        assert_eq!(store.coalesce.shard_active_flights(target_shard), SHARD_CAP);
        assert_eq!(store.coalesce_active_flights(), SHARD_CAP);

        // 2. While `target_shard` is 100% full, launch concurrent followers for `/hot` (both GET and HEAD)
        //    alongside a flood of distinct cold-miss keys on the same shard.
        let mut hot_get_followers = Vec::new();
        for _ in 0..6 {
            let cache = Arc::clone(&cache);
            let origin: Arc<dyn Handler> = origin.clone();
            hot_get_followers.push(tokio::spawn(async move {
                send(cache, origin, http::Method::GET, "/hot").await
            }));
        }
        let mut hot_head_followers = Vec::new();
        for _ in 0..2 {
            let cache = Arc::clone(&cache);
            let origin: Arc<dyn Handler> = origin.clone();
            hot_head_followers.push(tokio::spawn(async move {
                send(cache, origin, http::Method::HEAD, "/hot").await
            }));
        }

        let mut bypass_tasks = Vec::new();
        for path in &bypass_paths {
            let cache = Arc::clone(&cache);
            let origin: Arc<dyn Handler> = origin.clone();
            let path = path.clone();
            bypass_tasks.push(tokio::spawn(async move {
                send(cache, origin, http::Method::GET, &path).await
            }));
        }

        // 3. Every bypassed cold-miss request must proceed concurrently to the origin (passing the 6-way
        //    barrier), succeed with 200 OK, and store normally, while the shard table size never exceeds
        //    `SHARD_CAP`.
        for (path, task) in bypass_paths.iter().zip(bypass_tasks) {
            let mut res = task.await.unwrap();
            assert_eq!(res.status_code, Some(StatusCode::OK));
            assert_eq!(cache_status(&res), "gatel; fwd=miss; stored");
            assert_eq!(body_string(&mut res), format!("{path}#1"));
            assert!(store.coalesce.shard_active_flights(target_shard) <= SHARD_CAP);
        }

        assert_eq!(
            origin.peak_bypass.load(Ordering::SeqCst),
            BYPASS_CONCURRENCY,
            "key-budget bypass must forward concurrently to origin rather than rejecting or serializing"
        );
        assert_eq!(
            store.coalesce_bypassed_key_budget(),
            BYPASS_CONCURRENCY as u64,
            "only the excess distinct cold keys should increment the key-budget bypass counter"
        );
        assert_eq!(store.coalesce_bypassed_waiters(), 0);
        assert_eq!(store.coalesce.shard_active_flights(target_shard), SHARD_CAP);

        // Bypassed responses that stored are immediately reusable as cache hits.
        for path in &bypass_paths {
            let origin_dyn: Arc<dyn Handler> = origin.clone();
            let mut cached = send(Arc::clone(&cache), origin_dyn, http::Method::GET, path).await;
            assert_eq!(cached.status_code, Some(StatusCode::OK));
            assert!(cache_status(&cached).starts_with("gatel; hit;"));
            assert_eq!(body_string(&mut cached), format!("{path}#1"));
        }

        // Yield briefly so all `/hot` followers are parked before releasing the leader.
        tokio::task::yield_now().await;
        assert_eq!(
            origin.counts.lock().unwrap().get("/hot").copied(),
            Some(1),
            "hot key followers must park rather than hitting origin while shard is full"
        );
        assert_eq!(store.coalesce_bypassed_key_budget(), BYPASS_CONCURRENCY as u64);

        // 4. Release `/hot` and `pinned_path`: all 8 followers on `/hot` collapse to 1 origin hit.
        origin.release_gated.notify_waiters();

        let mut hot_leader_res = hot_leader.await.unwrap();
        assert_eq!(hot_leader_res.status_code, Some(StatusCode::OK));
        assert_eq!(cache_status(&hot_leader_res), "gatel; fwd=miss; stored");
        assert_eq!(body_string(&mut hot_leader_res), "/hot#1");

        let mut pinned_res = pinned_leader.await.unwrap();
        assert_eq!(pinned_res.status_code, Some(StatusCode::OK));
        assert_eq!(body_string(&mut pinned_res), format!("{pinned_path}#1"));

        for follower in hot_get_followers {
            let mut res = follower.await.unwrap();
            assert_eq!(res.status_code, Some(StatusCode::OK));
            let status = cache_status(&res);
            assert!(
                status.contains("hit;") && status.contains("collapsed"),
                "{status}"
            );
            assert_eq!(body_string(&mut res), "/hot#1");
        }
        for follower in hot_head_followers {
            let mut res = follower.await.unwrap();
            assert_eq!(res.status_code, Some(StatusCode::OK));
            let status = cache_status(&res);
            assert!(
                status.contains("hit;") && status.contains("collapsed"),
                "{status}"
            );
            assert!(body_string(&mut res).is_empty());
        }

        assert_eq!(origin.counts.lock().unwrap().get("/hot").copied(), Some(1));
        assert_eq!(store.coalesce_active_flights(), 0);
    })
    .await
    .expect("coalescer key-budget & concurrent origin test timed out");
}

struct ScriptedGet {
    arrived: oneshot::Sender<()>,
    release: oneshot::Receiver<&'static str>,
}

struct ScriptedOrigin {
    get_steps: Mutex<Vec<ScriptedGet>>,
    get_calls: AtomicUsize,
}

#[async_trait]
impl Handler for ScriptedOrigin {
    async fn handle(&self, request: &mut Request, _: &mut Depot, response: &mut Response, _: &mut FlowCtrl) {
        if request.method() == http::Method::POST {
            response.status_code(StatusCode::OK);
            return;
        }
        self.get_calls.fetch_add(1, Ordering::SeqCst);
        let step = self.get_steps.lock().unwrap().remove(0);
        let _ = step.arrived.send(());
        let body = step.release.await.unwrap();
        response.status_code(StatusCode::OK);
        response
            .headers_mut()
            .insert("cache-control", "max-age=300".parse().unwrap());
        *response.body_mut() = ResBody::Once(Bytes::from_static(body.as_bytes()));
    }
}

#[tokio::test]
async fn handler_cancellation_and_post_invalidation_release_slot_without_evicting_new_leader() {
    tokio::time::timeout(Duration::from_secs(10), async {
        // 1-key budget on the target shard makes slot accounting exact.
        let store = Arc::new(Store::with_coalesce_max_keys_per_shard(1024 * 1024, 1));
        let cache = handler(&store);

        let depot = request_context();
        let mut item_req = Request::default();
        *item_req.uri_mut() = "http://example.com/item".parse().unwrap();
        let target_shard = store.index(&cache.key(&item_req, &depot).unwrap());
        let cancel_path = same_shard_paths(&cache, &store, target_shard, "/cancel", 1)
            .pop()
            .unwrap();

        let (cancel_arrived_tx, cancel_arrived_rx) = oneshot::channel();
        let (_cancel_release_tx, cancel_release_rx) = oneshot::channel();
        let (old_arrived_tx, old_arrived_rx) = oneshot::channel();
        let (old_release_tx, old_release_rx) = oneshot::channel();
        let (new_arrived_tx, new_arrived_rx) = oneshot::channel();
        let (new_release_tx, new_release_rx) = oneshot::channel();

        let origin = Arc::new(ScriptedOrigin {
            get_steps: Mutex::new(vec![
                ScriptedGet {
                    arrived: cancel_arrived_tx,
                    release: cancel_release_rx,
                },
                ScriptedGet {
                    arrived: old_arrived_tx,
                    release: old_release_rx,
                },
                ScriptedGet {
                    arrived: new_arrived_tx,
                    release: new_release_rx,
                },
            ]),
            get_calls: AtomicUsize::new(0),
        });

        // 1. Aborting an in-flight leader immediately frees the 1-key shard budget.
        let cancelled = tokio::spawn({
            let cache = Arc::clone(&cache);
            let origin: Arc<dyn Handler> = origin.clone();
            let path = cancel_path.clone();
            async move { send(cache, origin, http::Method::GET, &path).await }
        });
        cancel_arrived_rx.await.unwrap();
        assert_eq!(store.coalesce.shard_active_flights(target_shard), 1);

        cancelled.abort();
        assert!(cancelled.await.unwrap_err().is_cancelled());
        assert_eq!(store.coalesce.shard_active_flights(target_shard), 0);

        // 2. `/item` acquires the freed shard slot as `old_leader`.
        let old_leader = tokio::spawn({
            let cache = Arc::clone(&cache);
            let origin: Arc<dyn Handler> = origin.clone();
            async move { send(cache, origin, http::Method::GET, "/item").await }
        });
        old_arrived_rx.await.unwrap();
        assert_eq!(store.coalesce.shard_active_flights(target_shard), 1);

        // 3. A write (`POST /item`) invalidates `/item`, detaching `old_leader` and releasing the shard key
        //    slot while `old_leader` is still in flight.
        let post_res = send(
            Arc::clone(&cache),
            origin.clone() as Arc<dyn Handler>,
            http::Method::POST,
            "/item",
        )
        .await;
        assert_eq!(post_res.status_code, Some(StatusCode::OK));
        assert_eq!(store.coalesce.shard_active_flights(target_shard), 0);

        // 4. A fresh `GET /item` becomes `new_leader` in that freed slot, and a follower joins it.
        let new_leader = tokio::spawn({
            let cache = Arc::clone(&cache);
            let origin: Arc<dyn Handler> = origin.clone();
            async move { send(cache, origin, http::Method::GET, "/item").await }
        });
        new_arrived_rx.await.unwrap();
        assert_eq!(store.coalesce.shard_active_flights(target_shard), 1);
        assert_eq!(store.coalesce_bypassed_key_budget(), 0);

        let mut follower_before_old_finishes = Box::pin(send(
            Arc::clone(&cache),
            origin.clone() as Arc<dyn Handler>,
            http::Method::GET,
            "/item",
        ));
        assert!(futures_util::poll!(&mut follower_before_old_finishes).is_pending());

        // 5. `old_leader` finishes late (`fill-rejected`). Dropping its stale `LeaderGuard` MUST NOT delete
        //    `new_leader` from the shard table or wake `new_leader`'s followers.
        old_release_tx.send("stale-pre-post").unwrap();
        let mut old_res = old_leader.await.unwrap();
        assert!(cache_status(&old_res).contains("detail=fill-rejected"));
        assert_eq!(body_string(&mut old_res), "stale-pre-post");

        assert_eq!(
            store.coalesce.shard_active_flights(target_shard),
            1,
            "stale leader guard drop must not evict the re-elected leader"
        );
        assert!(futures_util::poll!(&mut follower_before_old_finishes).is_pending());

        // Another request arriving after `old_leader` dropped must still join `new_leader`
        // as a collapsed follower rather than electing a duplicate leader.
        let mut follower_after_old_finishes = Box::pin(send(
            Arc::clone(&cache),
            origin.clone() as Arc<dyn Handler>,
            http::Method::GET,
            "/item",
        ));
        assert!(futures_util::poll!(&mut follower_after_old_finishes).is_pending());
        assert_eq!(origin.get_calls.load(Ordering::SeqCst), 3);
        assert_eq!(store.coalesce_bypassed_key_budget(), 0);

        // 6. Release `new_leader`: both followers receive `"fresh-post-write"` as collapsed hits.
        new_release_tx.send("fresh-post-write").unwrap();
        let mut new_res = new_leader.await.unwrap();
        assert_eq!(cache_status(&new_res), "gatel; fwd=miss; stored");
        assert_eq!(body_string(&mut new_res), "fresh-post-write");

        let mut f1 = follower_before_old_finishes.await;
        assert!(cache_status(&f1).contains("collapsed"), "{}", cache_status(&f1));
        assert_eq!(body_string(&mut f1), "fresh-post-write");

        let mut f2 = follower_after_old_finishes.await;
        assert!(cache_status(&f2).contains("collapsed"), "{}", cache_status(&f2));
        assert_eq!(body_string(&mut f2), "fresh-post-write");

        assert_eq!(origin.get_calls.load(Ordering::SeqCst), 3);
        assert_eq!(store.coalesce_active_flights(), 0);
    })
    .await
    .expect("handler cancellation & invalidation coalesce test timed out");
}
