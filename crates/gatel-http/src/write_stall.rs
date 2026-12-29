//! Time only pending writes or frames ready for delivery. An upstream pause
//! (including an idle SSE stream) has no delivery deadline.
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use gatel_observe::metrics::Pressure;
use http_body::{Body, Frame};
use http_body_util::{BodyExt, Either};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::{Notify, mpsc};
use tokio::time::Sleep;

use crate::connection_activity::{Body as Active, Request};

pub(crate) struct Transport<T> {
    inner: T,
    limit: Option<Duration>,
    timer: Option<Pin<Box<Sleep>>>,
    pressure: Arc<Pressure>,
}

impl<T> Transport<T> {
    pub fn new(inner: T, limit: Option<Duration>, pressure: Arc<Pressure>) -> Self {
        Self {
            inner,
            limit,
            timer: None,
            pressure,
        }
    }
    fn check<R>(&mut self, cx: &mut Context<'_>, result: Poll<io::Result<R>>) -> Poll<io::Result<R>> {
        if result.is_ready() {
            if let (Some(timer), Some(limit)) = (self.timer.take(), self.limit) {
                self.pressure
                    .transport_wait
                    .record((timer.deadline() - limit).elapsed());
            }
        } else if let Some(limit) = self.limit {
            let timer = self
                .timer
                .get_or_insert_with(|| Box::pin(tokio::time::sleep(limit)));
            if timer.as_mut().poll(cx).is_ready() {
                self.pressure.transport_timeouts.increment();
                self.pressure.transport_wait.record(limit);
                self.timer = None;
                return Poll::Ready(Err(io::ErrorKind::TimedOut.into()));
            }
        }
        result
    }
}

impl<T: AsyncRead + Unpin> AsyncRead for Transport<T> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for Transport<T> {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        let result = Pin::new(&mut self.inner).poll_write(cx, buf);
        self.check(cx, result)
    }
    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let result = Pin::new(&mut self.inner).poll_write_vectored(cx, buf);
        self.check(cx, result)
    }
    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let result = Pin::new(&mut self.inner).poll_flush(cx);
        self.check(cx, result)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let result = Pin::new(&mut self.inner).poll_shutdown(cx);
        self.check(cx, result)
    }
}

type Item = Option<Result<Frame<Bytes>, salvo_core::BoxedError>>;

type StreamWork = Pin<Box<dyn Future<Output = ()> + Send>>;

/// Hyper may stop polling a flow-controlled stream entirely. Drive a bounded
/// number of registered stream futures with the connection, including during
/// graceful drain. Dropping the connection cancels even pending upstream I/O.
#[derive(Clone)]
pub(crate) struct Registrar(mpsc::Sender<StreamWork>);

pub(crate) type Registration = (Duration, Arc<Pressure>, Registrar);

pub(crate) struct Driver(Option<mpsc::Receiver<StreamWork>>);

impl Driver {
    pub fn new(
        limit: Option<Duration>,
        pressure: Arc<Pressure>,
        h2_streams: u32,
    ) -> (Self, Option<Registration>) {
        let Some(limit) = limit else {
            return (Self(None), None);
        };
        let capacity = (16_u32.max(h2_streams) as usize).min(tokio::sync::Semaphore::MAX_PERMITS);
        let (tx, rx) = mpsc::channel(capacity);
        (Self(Some(rx)), Some((limit, pressure, Registrar(tx))))
    }

    pub async fn run<F: Future>(self, connection: F) -> F::Output {
        use futures_util::stream::{FuturesUnordered, StreamExt};
        let Some(mut registrations) = self.0 else {
            return connection.await;
        };
        let mut streams = FuturesUnordered::new();
        tokio::pin!(connection);
        loop {
            tokio::select! {
                result = &mut connection => return result,
                Some(stream) = registrations.recv() => streams.push(stream),
                Some(()) = streams.next(), if !streams.is_empty() => {}
            }
        }
    }
}

// A permit from poll_frame is Hyper's demand signal. Never poll another body
// on a stalled stream once one frame is waiting for that permit.
pub(crate) struct Delivery {
    demand: Arc<Notify>,
    frames: mpsc::Receiver<Item>,
    pending: bool,
    done: bool,
}
impl Body for Delivery {
    type Data = Bytes;
    type Error = salvo_core::BoxedError;
    fn is_end_stream(&self) -> bool {
        self.done
    }
    fn poll_frame(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Item> {
        if self.done {
            return Poll::Ready(None);
        }
        if !self.pending {
            self.demand.notify_one();
            self.pending = true;
        }
        let item = std::task::ready!(self.frames.poll_recv(cx))
            .unwrap_or_else(|| Some(Err(io::Error::from(io::ErrorKind::TimedOut).into())));
        self.pending = false;
        self.done = !matches!(item, Some(Ok(_)));
        Poll::Ready(item)
    }
}

pub(crate) async fn response<B>(
    inner: B,
    mut request: Request,
    h2: bool,
    timeout: Option<Registration>,
) -> Either<Active<B>, Delivery>
where
    B: Body<Data = Bytes> + Send + Unpin + 'static,
    B::Error: Into<salvo_core::BoxedError> + Send,
{
    let Some((limit, pressure, registrar)) = timeout.filter(|_| !inner.is_end_stream()) else {
        return Either::Left(Active::new(inner, request));
    };
    request.age = Some(pressure.ages.begin());
    if !h2 {
        return Either::Left(Active::new(inner, request));
    };
    // Reuse one demand permit and one response queue for the stream. The
    // independent deadline must still fire if Hyper never polls us again.
    let demand = Arc::new(Notify::new());
    let requests = demand.clone();
    let (tx, frames) = mpsc::channel(1);
    let cancel = tx.clone();
    let produce = async move {
        let _request = request;
        let mut inner = inner;
        loop {
            let item = inner.frame().await.map(|result| result.map_err(Into::into));
            // EOF is not pending data. Release the response and permit now,
            // even if flow control delays Hyper's final poll indefinitely.
            if item.is_none() {
                drop(inner);
                drop(_request);
                let _ = tx.send(None).await;
                return;
            }
            let done = !matches!(item, Some(Ok(_)));
            match tokio::time::timeout(limit, requests.notified()).await {
                Ok(()) => (),
                Err(_) => {
                    if matches!(item, Some(Ok(_))) {
                        pressure.stream_timeouts.increment();
                    }
                    return;
                }
            };
            if tx.send(item).await.is_err() || done {
                return;
            }
        }
    };
    // An idle upstream has no write deadline. A reset still has to drop its
    // pending read, even if the upstream never wakes its reader.
    let stream = async move {
        tokio::select! {
            biased;
            _ = cancel.closed() => {},
            _ = produce => {},
        }
    };
    // Registration waits only for the owning driver to accept the stream.
    // A closed receiver means that connection teardown has already started.
    let _ = registrar.0.send(Box::pin(stream)).await;
    Either::Right(Delivery {
        demand,
        frames,
        pending: false,
        done: false,
    })
}

#[cfg(test)]
mod tests {
    use tokio::io::AsyncWriteExt;

    use super::*;
    use crate::connection_activity::Activity;

    #[tokio::test(start_paused = true)]
    async fn stalled_transport_times_out_only_after_backpressure() {
        let (io, _peer) = tokio::io::duplex(1);
        let mut transport = Transport::new(io, Some(Duration::from_secs(2)), Arc::default());
        tokio::time::sleep(Duration::from_secs(3)).await;
        transport.write_all(b"a").await.unwrap();
        assert_eq!(
            transport.write_all(b"b").await.unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
    }

    #[tokio::test(start_paused = true)]
    async fn stalled_h2_drops_request_without_another_poll() {
        let activity = Activity::new();
        let (driver, registrar) = Driver::new(Some(Duration::from_secs(1)), Arc::default(), 16);
        driver
            .run(async {
                let mut body = response(
                    http_body_util::Full::new(Bytes::from_static(b"data")),
                    activity.request(),
                    true,
                    registrar,
                )
                .await;
                tokio::time::timeout(Duration::from_secs(3), activity.expired(Duration::from_secs(1)))
                    .await
                    .unwrap();
                assert!(body.frame().await.unwrap().is_err());
            })
            .await;
    }

    #[tokio::test(start_paused = true)]
    async fn cancelled_idle_stream_does_not_await_an_upstream_frame() {
        let activity = Activity::new();
        let pressure = Arc::<Pressure>::default();
        let (driver, registrar) = Driver::new(Some(Duration::from_secs(1)), pressure.clone(), 16);
        driver
            .run(async {
                let upstream = http_body_util::StreamBody::new(futures_util::stream::pending::<
                    Result<Frame<Bytes>, std::io::Error>,
                >());
                let body = response(upstream, activity.request(), true, registrar).await;
                tokio::time::sleep(Duration::from_secs(3)).await;
                assert!(
                    tokio::time::timeout(
                        Duration::from_secs(1),
                        activity.expired(Duration::from_millis(10))
                    )
                    .await
                    .is_err()
                );
                drop(body);
                tokio::time::timeout(
                    Duration::from_secs(1),
                    activity.expired(Duration::from_millis(10)),
                )
                .await
                .unwrap();
            })
            .await;
    }

    #[tokio::test]
    async fn connection_teardown_releases_all_pending_frames() {
        let activity = Activity::new();
        let (driver, registrar) = Driver::new(Some(Duration::from_secs(60)), Arc::default(), 64);
        let mut bodies = driver
            .run(async {
                let mut responses = Vec::new();
                for _ in 0..64 {
                    responses.push(
                        response(
                            http_body_util::Full::new(Bytes::from_static(b"held")),
                            activity.request(),
                            true,
                            registrar.clone(),
                        )
                        .await,
                    );
                }
                responses
            })
            .await;
        tokio::time::timeout(Duration::from_secs(1), activity.expired(Duration::ZERO))
            .await
            .unwrap();
        for body in &mut bodies {
            assert!(body.frame().await.unwrap().is_err());
        }
    }

    #[tokio::test]
    async fn registrar_channel_matches_configured_h2_stream_concurrency() {
        let activity = Activity::new();
        let (driver, registrar) = Driver::new(Some(Duration::from_secs(60)), Arc::default(), 128);
        // Enqueue 64 streams before Driver::run polls the receiver; a hardcoded
        // 16-slot buffer would block on the 17th stream registration.
        let mut bodies = Vec::with_capacity(64);
        for _ in 0..64 {
            let body = tokio::time::timeout(
                Duration::from_millis(50),
                response(
                    http_body_util::Full::new(Bytes::from_static(b"queued")),
                    activity.request(),
                    true,
                    registrar.clone(),
                ),
            )
            .await
            .expect("registration must not stall below h2_streams");
            bodies.push(body);
        }
        driver.run(std::future::ready(())).await;
        for body in &mut bodies {
            assert!(body.frame().await.unwrap().is_err());
        }
    }
}
