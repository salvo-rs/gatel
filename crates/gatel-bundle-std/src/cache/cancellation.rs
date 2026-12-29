//! Cancellation before validation returns and during replacement body collection.
use std::io;
use std::sync::Mutex;
use std::task::Poll;

use bytes::Bytes;
use tokio::sync::oneshot;

use super::*;

struct Origin {
    conditional: bool,
    status: Option<StatusCode>,
}

#[async_trait]
impl Handler for Origin {
    async fn handle(&self, request: &mut Request, _: &mut Depot, response: &mut Response, _: &mut FlowCtrl) {
        assert_eq!(request.headers().contains_key("if-none-match"), self.conditional);
        let Some(status) = self.status else {
            return std::future::pending().await;
        };
        response.status_code(status);
        response.headers_mut().insert("etag", "\"v1\"".parse().unwrap());
        response
            .headers_mut()
            .insert("cache-control", "max-age=600".parse().unwrap());
        if status == StatusCode::OK {
            *response.body_mut() = ResBody::Once(Bytes::from_static(b"new"));
        }
    }
}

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

async fn validate(store: &Arc<Store>, path: &str, conditional: bool, status: Option<StatusCode>) -> Response {
    let handler = Arc::new(CacheHandler {
        store: store.clone(),
        max_entry: 1024,
        default_ttl: None,
        coalesce: false,
        coalesce_timeout: Duration::from_secs(5),
    });
    let mut request = Request::default();
    *request.uri_mut() = format!("http://example.com/{path}").parse().unwrap();
    let mut depot = request_context();
    let key = handler.key(&request, &depot).unwrap();
    let mut headers = http::HeaderMap::new();
    headers.insert("etag", "\"v1\"".parse().unwrap());
    store.put(
        key,
        String::new(),
        vec![],
        store::Entry {
            status: 200,
            headers,
            body: Bytes::from_static(b"old"),
            stored: std::time::Instant::now(),
            ttl: Duration::ZERO,
            age_on_arrival: Duration::ZERO,
        },
    );
    let mut ctrl = FlowCtrl::new(vec![handler, Arc::new(Origin { conditional, status })]);
    let mut response = Response::new();
    ctrl.call_next(&mut request, &mut depot, &mut response).await;
    response
}

#[tokio::test]
async fn pending_validations_charge_stale_payload_until_cancelled() {
    let store = Arc::new(Store::new(4096));
    let mut first = Box::pin(validate(&store, "a", true, None));
    let mut second = Box::pin(validate(&store, "b", true, None));
    assert!(futures_util::poll!(&mut first).is_pending());
    assert!(futures_util::poll!(&mut second).is_pending());
    assert_eq!(store.held_bytes(), 0);
    assert!(store.fills.reserve(4091).is_none());
    let rest = store.fills.reserve(4090).unwrap();
    // Without budget for the old bytes, fetch a fresh, unconditional response.
    let mut fallback = validate(&store, "c", false, Some(StatusCode::OK)).await;
    assert!(matches!(fallback.body_mut(), ResBody::Once(body) if body == "new"));
    assert!(
        fallback.headers()["cache-status"]
            .to_str()
            .unwrap()
            .contains("fill-budget")
    );
    drop(first);
    assert!(store.fills.reserve(3).is_some());
    assert!(store.fills.reserve(4).is_none());
    drop(second);
    drop(rest);
    assert!(store.fills.reserve(4096).is_some());
    assert_eq!(store.remembered_resources(), 0);
}

#[tokio::test]
async fn validation_reuses_or_releases_its_charge_before_collecting() {
    for status in [StatusCode::NOT_MODIFIED, StatusCode::OK, StatusCode::BAD_GATEWAY] {
        let store = Arc::new(Store::new(4096));
        let rest = store.fills.reserve(4093).unwrap();
        let mut response = validate(&store, "a", true, Some(status)).await;
        if status == StatusCode::BAD_GATEWAY {
            assert_eq!(response.status_code, Some(status));
        } else {
            let expected = if status == StatusCode::NOT_MODIFIED {
                "old"
            } else {
                "new"
            };
            assert!(matches!(response.body_mut(), ResBody::Once(body) if body == expected));
            assert!(
                response.headers()["cache-status"]
                    .to_str()
                    .unwrap()
                    .contains("stored")
            );
        }
        drop(rest);
        assert!(store.fills.reserve(4096).is_some());
    }
}

struct Released(Option<oneshot::Sender<()>>);
impl Drop for Released {
    fn drop(&mut self) {
        if let Some(sender) = self.0.take() {
            let _ = sender.send(());
        }
    }
}

struct PendingBody(Mutex<Option<(oneshot::Sender<()>, oneshot::Sender<()>)>>);
#[async_trait]
impl Handler for PendingBody {
    async fn handle(&self, _: &mut Request, _: &mut Depot, response: &mut Response, _: &mut FlowCtrl) {
        let (ready, released) = self.0.lock().unwrap().take().unwrap();
        let mut ready = Some(ready);
        let owner = Released(Some(released));
        response.status_code(StatusCode::OK);
        response
            .headers_mut()
            .insert("cache-control", "max-age=600".parse().unwrap());
        response.stream(futures_util::stream::poll_fn(move |_| {
            let _keep_alive = &owner;
            if let Some(ready) = ready.take() {
                let _ = ready.send(());
            }
            Poll::<Option<Result<Bytes, io::Error>>>::Pending
        }));
    }
}

#[tokio::test]
async fn aborting_body_collection_releases_body_and_retires_only_observed_copy() {
    tokio::time::timeout(Duration::from_secs(5), async {
        for replace in [false, true] {
            let store = Arc::new(Store::new(4096));
            let handler = Arc::new(CacheHandler {
                store: store.clone(),
                max_entry: 1024,
                default_ttl: None,
                coalesce: false,
                coalesce_timeout: Duration::from_secs(5),
            });
            let mut request = Request::default();
            *request.uri_mut() = "http://example.com/".parse().unwrap();
            request
                .headers_mut()
                .insert("cache-control", "no-cache".parse().unwrap());
            let mut depot = request_context();
            let key = handler.key(&request, &depot).unwrap();
            let entry = |body: &'static [u8]| store::Entry {
                status: 200,
                headers: http::HeaderMap::new(),
                body: Bytes::from_static(body),
                stored: std::time::Instant::now(),
                ttl: Duration::from_secs(600),
                age_on_arrival: Duration::ZERO,
            };
            store.put(key.clone(), String::new(), vec![], entry(b"old"));
            let (started, ready) = oneshot::channel();
            let (released, closed) = oneshot::channel();
            let task = tokio::spawn(async move {
                let mut ctrl = FlowCtrl::new(vec![
                    handler,
                    Arc::new(PendingBody(Mutex::new(Some((started, released))))),
                ]);
                ctrl.call_next(&mut request, &mut depot, &mut Response::new())
                    .await;
            });
            ready.await.unwrap();
            if replace {
                store.put(key.clone(), String::new(), vec![], entry(b"new"));
            }
            task.abort();
            assert!(task.await.unwrap_err().is_cancelled());
            closed.await.unwrap();
            if replace {
                assert_eq!(store.get(&key, "").unwrap().body, "new");
            } else {
                assert!(store.get(&key, "").is_none());
                assert_eq!(store.remembered_resources(), 0);
            }
        }
    })
    .await
    .expect("cache collection cancellation timed out");
}
