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
use tokio::sync::{mpsc, oneshot};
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

// H2 flow control can stop polling a single response entirely. Its producer
// owns the request guard and at most one frame, and waits for consumer demand
// independently of the connection driver.
pub(crate) struct Delivery {
    demand: mpsc::Sender<oneshot::Sender<Item>>,
    pending: Option<oneshot::Receiver<Item>>,
    task: tokio::task::JoinHandle<()>,
    done: bool,
}
impl Drop for Delivery {
    fn drop(&mut self) {
        self.task.abort();
    }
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
        if self.pending.is_none() {
            let (tx, rx) = oneshot::channel();
            let _ = self.demand.try_send(tx);
            self.pending = Some(rx);
        }
        let result = std::task::ready!(Pin::new(self.pending.as_mut().unwrap()).poll(cx));
        self.pending = None;
        let item = result.unwrap_or_else(|_| Some(Err(io::Error::from(io::ErrorKind::TimedOut).into())));
        self.done = !matches!(item, Some(Ok(_)));
        Poll::Ready(item)
    }
}

pub(crate) fn response<B>(
    inner: B,
    mut request: Request,
    h2: bool,
    timeout: Option<(Duration, Arc<Pressure>)>,
) -> Either<Active<B>, Delivery>
where
    B: Body<Data = Bytes> + Send + Unpin + 'static,
    B::Error: Into<salvo_core::BoxedError> + Send,
{
    let Some((limit, pressure)) = timeout.filter(|_| !inner.is_end_stream()) else {
        return Either::Left(Active::new(inner, request));
    };
    request.age = Some(pressure.ages.begin());
    if !h2 {
        return Either::Left(Active::new(inner, request));
    };
    let (demand, mut requests) = mpsc::channel::<oneshot::Sender<Item>>(1);
    let task = tokio::spawn(async move {
        let _request = request;
        let mut inner = inner;
        loop {
            let item = inner.frame().await.map(|result| result.map_err(Into::into));
            // EOF is not pending data. Release the response and permit now,
            // even if flow control delays Hyper's final poll indefinitely.
            if item.is_none() {
                drop(inner);
                drop(_request);
                if let Some(tx) = requests.recv().await {
                    let _ = tx.send(None);
                }
                return;
            }
            let done = !matches!(item, Some(Ok(_)));
            let tx = match tokio::time::timeout(limit, requests.recv()).await {
                Ok(Some(tx)) => tx,
                Ok(None) => return,
                Err(_) => {
                    if matches!(item, Some(Ok(_))) {
                        pressure.stream_timeouts.increment();
                    }
                    return;
                }
            };
            if tx.send(item).is_err() || done {
                return;
            }
        }
    });
    Either::Right(Delivery {
        demand,
        pending: None,
        task,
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
        let mut body = response(
            http_body_util::Full::new(Bytes::from_static(b"data")),
            activity.request(),
            true,
            Some((Duration::from_secs(1), Arc::default())),
        );
        tokio::task::yield_now().await;
        tokio::time::timeout(Duration::from_secs(3), activity.expired(Duration::from_secs(1)))
            .await
            .unwrap();
        assert!(body.frame().await.unwrap().is_err());
    }
}
