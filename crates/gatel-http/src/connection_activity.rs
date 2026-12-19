//! HTTP idle means no complete request is being handled or sent. Transport
//! chatter and partial heads do not extend it; active response streams do.
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::sync::Notify;
use tokio::time::Instant;

#[derive(Clone)]
pub(crate) struct Activity(Arc<Inner>);

struct Inner {
    state: Mutex<State>,
    idle: Notify,
}

struct State {
    active: usize,
    idle_since: Instant,
    waiting: bool,
}

impl Activity {
    pub fn new() -> Self {
        Self(Arc::new(Inner {
            state: Mutex::new(State {
                active: 0,
                idle_since: Instant::now(),
                waiting: false,
            }),
            idle: Notify::new(),
        }))
    }

    pub fn begin_http(&self) {
        self.0.state.lock().unwrap().idle_since = Instant::now();
    }

    pub fn request(&self) -> Request {
        self.0.state.lock().unwrap().active += 1;
        Request {
            activity: self.clone(),
            permit: None,
            age: None,
        }
    }

    // Only the connection owner waits here. Short exchanges update the next
    // deadline without waking that task or recreating its timer. If a response
    // spans the deadline, park until the last active guard is dropped.
    pub async fn expired(&self, timeout: Duration) {
        loop {
            let deadline = {
                let mut state = self.0.state.lock().unwrap();
                if state.active == 0 {
                    if state.idle_since.elapsed() >= timeout {
                        return;
                    }
                    Some(state.idle_since + timeout)
                } else {
                    state.waiting = true;
                    None
                }
            };
            match deadline {
                Some(at) => tokio::time::sleep_until(at).await,
                // notify_one retains a permit across the unlock-to-await gap.
                None => self.0.idle.notified().await,
            }
        }
    }
}

pub(crate) struct Request {
    activity: Activity,
    pub permit: Option<crate::request_budget::Permit>,
    pub age: Option<gatel_observe::ages::Active>,
}

impl Drop for Request {
    fn drop(&mut self) {
        let inner = &self.activity.0;
        let notify = {
            let mut state = inner.state.lock().unwrap();
            state.active -= 1;
            if state.active != 0 {
                return;
            }
            state.idle_since = Instant::now();
            std::mem::take(&mut state.waiting)
        };
        if notify {
            inner.idle.notify_one();
        }
    }
}

pin_project_lite::pin_project! {
    pub(crate) struct Body<B> {
        #[pin]
        inner: B,
        request: Option<Request>,
    }
}

impl<B: http_body::Body> Body<B> {
    pub fn new(inner: B, request: Request) -> Self {
        let request = (!inner.is_end_stream()).then_some(request);
        Self { inner, request }
    }
}

impl<B: http_body::Body> http_body::Body for Body<B> {
    type Data = B::Data;
    type Error = B::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<http_body::Frame<Self::Data>, Self::Error>>> {
        let mut this = self.project();
        let result = this.inner.as_mut().poll_frame(cx);
        if matches!(&result, Poll::Ready(None | Some(Err(_)))) || this.inner.is_end_stream() {
            this.request.take();
        }
        result
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }
    fn size_hint(&self) -> http_body::SizeHint {
        self.inner.size_hint()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test(start_paused = true)]
    async fn short_requests_do_not_wake_the_idle_driver() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::task::{Wake, Waker};
        #[derive(Default)]
        struct Counter(AtomicUsize);
        impl Wake for Counter {
            fn wake(self: Arc<Self>) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }
        let activity = Activity::new();
        let expired = activity.expired(Duration::from_secs(10));
        tokio::pin!(expired);
        let wakes = Arc::new(Counter::default());
        let waker = Waker::from(wakes.clone());
        let mut cx = Context::from_waker(&waker);
        for _ in 0..64 {
            assert!(expired.as_mut().poll(&mut cx).is_pending());
            drop(activity.request());
        }
        assert_eq!(wakes.0.load(Ordering::Relaxed), 0);
        tokio::time::advance(Duration::from_secs(9)).await;
        drop(activity.request());
        tokio::time::advance(Duration::from_secs(2)).await;
        assert!(expired.as_mut().poll(&mut cx).is_pending());
        tokio::time::advance(Duration::from_secs(8)).await;
        assert!(expired.as_mut().poll(&mut cx).is_ready());
    }

    #[tokio::test(start_paused = true)]
    async fn only_the_last_finished_request_starts_the_idle_period() {
        let activity = Activity::new();
        activity.begin_http();
        let a = activity.request();
        let b = activity.request();
        let expired = activity.expired(Duration::from_secs(1));
        tokio::pin!(expired);
        assert!(
            tokio::time::timeout(Duration::from_secs(2), &mut expired)
                .await
                .is_err()
        );
        drop(a);
        assert!(
            tokio::time::timeout(Duration::from_secs(2), &mut expired)
                .await
                .is_err()
        );
        drop(b);
        assert!(
            tokio::time::timeout(Duration::from_millis(900), &mut expired)
                .await
                .is_err()
        );
        tokio::time::timeout(Duration::from_millis(200), expired)
            .await
            .unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn cancelling_an_unfinished_response_releases_request_activity() {
        let activity = Activity::new();
        let pending = http_body_util::StreamBody::new(futures_util::stream::pending::<
            Result<http_body::Frame<bytes::Bytes>, std::convert::Infallible>,
        >());
        let body = Body::new(pending, activity.request());
        let expired = activity.expired(Duration::from_secs(1));
        tokio::pin!(expired);
        assert!(
            tokio::time::timeout(Duration::from_secs(2), &mut expired)
                .await
                .is_err()
        );
        drop(body);
        tokio::time::timeout(Duration::from_secs(2), expired)
            .await
            .unwrap();
    }
}
