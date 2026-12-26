//! Making a connection that does not exist yet.
//!
//! Everything between "the pool has nothing idle for this endpoint" and "there
//! is a sender to hand out": which addresses to try and in what order, over a
//! socket path or TCP, with or without TLS, speaking HTTP/1.1 or HTTP/2.
//!
//! One deadline covers all of it. `timeouts.connect` bounds resolving the name
//! as well as every address tried, because a budget spent per attempt would
//! multiply by however many replicas somebody happened to deploy.

use std::future::Future;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gatel_plan::{Timeouts, UpstreamProtocol};
use hyper::client::conn::{http1, http2};
use hyper_util::rt::TokioIo;
use tokio::net::TcpStream;

use super::{Body, CheckoutError, ConnectionPool};
use crate::endpoint::Endpoint;

/// A way to put a request on an open connection.
pub enum Sender {
    Http1(http1::SendRequest<Body>),
    /// HTTP/2 multiplexes, so one sender serves many concurrent requests and
    /// is cloned rather than checked out exclusively.
    Http2(Http2Sender),
}

/// A cloneable H2 dispatcher plus the driver's latest remote stream setting.
#[derive(Clone)]
pub struct Http2Sender {
    inner: http2::SendRequest<Body>,
    remote_limit: Arc<dyn Fn() -> StreamLimit + Send + Sync>,
    #[cfg(test)]
    driver_polls: Arc<std::sync::atomic::AtomicUsize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum StreamLimit {
    Known(usize),
    Polling,
}

struct Observation<T> {
    value: Option<T>,
    skipped: bool,
}

impl<T> Observation<T> {
    fn sample(&mut self, read: impl FnOnce(&T) -> usize) -> StreamLimit {
        match &self.value {
            Some(value) => StreamLimit::Known(read(value)),
            None => {
                self.skipped = true;
                StreamLimit::Polling
            }
        }
    }

    fn restore(&mut self, value: T) -> bool {
        self.value = Some(value);
        std::mem::take(&mut self.skipped)
    }
}

impl Http2Sender {
    pub(super) fn stream_limit(&self) -> StreamLimit {
        (self.remote_limit)()
    }
}

impl std::ops::Deref for Http2Sender {
    type Target = http2::SendRequest<Body>;
    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}
impl std::ops::DerefMut for Http2Sender {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.inner
    }
}

/// Hyper's I/O task can process GOAWAY without waking its dispatcher. Forward
/// its actual task polls, coalesced into one notification, instead of keeping
/// every idle dispatcher on a timer. Hyper also executes request body tasks
/// here; their progress may likewise change the dispatcher's work.
#[derive(Clone)]
struct DriverExecutor(Arc<tokio::sync::Notify>);

impl<F> hyper::rt::Executor<F> for DriverExecutor
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    fn execute(&self, future: F) {
        let changed = self.0.clone();
        tokio::spawn(async move {
            tokio::pin!(future);
            std::future::poll_fn(|cx| {
                let result = future.as_mut().poll(cx);
                changed.notify_one();
                result
            })
            .await
        });
    }
}

// No detached dial tasks. Returning drops any unfinished transport.
async fn race_families<T, E>(
    preferred: impl Future<Output = Result<T, E>>,
    alternate: impl Future<Output = Result<T, E>>,
    remaining: Duration,
) -> Result<T, E> {
    tokio::pin!(preferred);
    tokio::select! {
        biased;
        result = &mut preferred => return match result {
            Ok(value) => Ok(value),
            Err(_) => alternate.await,
        },
        _ = tokio::time::sleep((remaining / 2).min(Duration::from_millis(250))) => {}
    }
    tokio::pin!(alternate);
    tokio::select! {
        result = &mut preferred => match result {
            Ok(value) => Ok(value),
            Err(_) => alternate.await,
        },
        result = &mut alternate => match result {
            Ok(value) => Ok(value),
            Err(_) => preferred.await,
        },
    }
}

impl ConnectionPool {
    /// Reach the backend, and say which of its addresses answered.
    ///
    /// `timeouts.connect` bounds the whole of this - resolving the name if it
    /// has not been resolved yet, and every address tried - so a name with four
    /// dead addresses cannot take four times as long as one dead address does.
    pub(super) async fn dial(
        &self,
        endpoint: &Endpoint,
        slot: &super::EndpointPool,
        timeouts: &Timeouts,
    ) -> Result<(Sender, Option<SocketAddr>), CheckoutError> {
        // One timer owns the entire operation, including HTTP handshakes and
        // Unix sockets. Per-stage timers below may fail earlier, but can never
        // grant another connect budget after an earlier stage used it up.
        // Keep DNS, TLS and both handshake futures out of the checkout future.
        // Only a new connection needs this allocation. A reused connection
        // otherwise pays for the largest possible dial on every request.
        let dial = Box::pin(self.dial_inner(endpoint, slot, timeouts));
        connect_with_budget(timeouts.connect, dial).await
    }

    async fn dial_inner(
        &self,
        endpoint: &Endpoint,
        slot: &super::EndpointPool,
        timeouts: &Timeouts,
    ) -> Result<(Sender, Option<SocketAddr>), CheckoutError> {
        // A Unix socket is not reached by address: there is nothing to
        // resolve, nothing to rotate, and nothing that can go stale.
        if let Some(path) = endpoint.target.unix_path() {
            let sender = self.dial_unix(path, timeouts.connect, &slot.signals).await?;
            return Ok((sender, None));
        }

        let started = Instant::now();
        let addresses = self.addresses_for(endpoint, started, timeouts.connect).await?;

        let first = addresses
            .first()
            .ok_or(CheckoutError::ConnectTimeout(timeouts.connect))?;
        let prefer_v6 = first.is_ipv6();
        let addresses = addresses.as_slice();
        let family = |v6| async move {
            let mut last = CheckoutError::ConnectTimeout(timeouts.connect);
            for &address in addresses.iter().filter(|a| a.is_ipv6() == v6) {
                let Some(budget) = timeouts.connect.checked_sub(started.elapsed()) else {
                    break;
                };
                match self.dial_one(address, budget, &slot.signals).await {
                    Ok(sender) => return Ok((sender, Some(address))),
                    Err(error) => last = error,
                }
            }
            Err(last)
        };
        if addresses.iter().all(|a| a.is_ipv6() == prefer_v6) {
            return family(prefer_v6).await;
        }
        // Preserve the resolver's preferred family and order within each
        // family. A stalled first address cannot consume the other family's
        // entire budget. Both attempts share the outer deadline.
        let remaining = timeouts.connect.saturating_sub(started.elapsed());
        // A TLS handshake has a large future. Keep both competing states
        // off every checkout stack, including single-family pool hits.
        race_families(
            Box::pin(family(prefer_v6)),
            Box::pin(family(!prefer_v6)),
            remaining,
        )
        .await
    }

    /// The addresses to try, resolving on demand when a name has none yet.
    ///
    /// The resolver task fills this in the background, so this path is only
    /// reached in the moments after a start - but it has to exist, or the first
    /// request after a start would fail for a reason that has nothing to do
    /// with the backend.
    async fn addresses_for(
        &self,
        endpoint: &Endpoint,
        started: Instant,
        total: Duration,
    ) -> Result<Vec<SocketAddr>, CheckoutError> {
        let ordered = endpoint.dial_order();
        if !ordered.is_empty() {
            return Ok(ordered);
        }
        let budget = total
            .checked_sub(started.elapsed())
            .ok_or_else(|| CheckoutError::Resolve("no time left to look the name up".to_string()))?;
        let resolve = self.policy().resolve;
        let policy = gatel_plan::Resolve {
            timeout: budget.min(resolve.timeout),
            ..resolve
        };
        match crate::resolve::lookup(&endpoint.target, policy).await {
            Ok(addresses) => {
                endpoint.set_addresses(addresses);
                Ok(endpoint.dial_order())
            }
            Err(error) => Err(CheckoutError::Resolve(error)),
        }
    }

    /// Reach a backend over a Unix domain socket.
    ///
    /// Not behind a `cfg` at the call site: the configuration that names one
    /// is refused at compile time on a platform that has none, so this is the
    /// only place that has to know.
    #[cfg(unix)]
    async fn dial_unix(
        &self,
        path: &std::path::Path,
        budget: Duration,
        signals: &super::Signals,
    ) -> Result<Sender, CheckoutError> {
        let stream = match tokio::time::timeout(budget, tokio::net::UnixStream::connect(path)).await {
            Ok(Ok(stream)) => stream,
            Ok(Err(error)) => {
                return Err(CheckoutError::Connect(format!("{}: {error}", path.display())));
            }
            Err(_) => return Err(CheckoutError::ConnectTimeout(budget)),
        };
        // No `set_nodelay`: Nagle is a TCP thing, and a Unix socket has none.
        self.secure_and_handshake(stream, budget, signals).await
    }

    #[cfg(not(unix))]
    async fn dial_unix(
        &self,
        path: &std::path::Path,
        _budget: Duration,
        _signals: &super::Signals,
    ) -> Result<Sender, CheckoutError> {
        Err(CheckoutError::Connect(format!(
            "{}: Unix sockets need a Unix-like operating system",
            path.display()
        )))
    }

    async fn dial_one(
        &self,
        address: SocketAddr,
        budget: Duration,
        signals: &super::Signals,
    ) -> Result<Sender, CheckoutError> {
        let stream = match tokio::time::timeout(budget, TcpStream::connect(address)).await {
            Ok(Ok(stream)) => stream,
            Ok(Err(error)) => return Err(CheckoutError::Connect(format!("{address}: {error}"))),
            Err(_) => return Err(CheckoutError::ConnectTimeout(budget)),
        };
        // Interactive traffic; batching small writes only adds latency.
        let _ = stream.set_nodelay(true);
        self.secure_and_handshake(stream, budget, signals).await
    }

    /// Wrap a connected socket in TLS when the configuration asked for it, and
    /// speak HTTP over whatever came out.
    ///
    /// The handshake is bounded by the same deadline as the connection it is
    /// part of. A backend that accepts and then says nothing must not hold a
    /// slot for longer than dialling one would have.
    async fn secure_and_handshake<IO>(
        &self,
        stream: IO,
        budget: Duration,
        signals: &super::Signals,
    ) -> Result<Sender, CheckoutError>
    where
        IO: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + Sync + 'static,
    {
        match &self.tls {
            None => self.handshake(TokioIo::new(stream), signals).await,
            Some(tls) => {
                let secured = match tokio::time::timeout(budget, tls.connect(stream)).await {
                    Ok(Ok(secured)) => secured,
                    Ok(Err(error)) => return Err(CheckoutError::Connect(error)),
                    Err(_) => return Err(CheckoutError::ConnectTimeout(budget)),
                };
                self.handshake(TokioIo::new(secured), signals).await
            }
        }
    }

    /// The HTTP handshake, over whichever transport got here.
    async fn handshake<IO>(&self, io: TokioIo<IO>, signals: &super::Signals) -> Result<Sender, CheckoutError>
    where
        IO: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
    {
        match self.protocol {
            UpstreamProtocol::Http1 => {
                let (sender, connection) = http1::handshake(io)
                    .await
                    .map_err(|error| CheckoutError::Handshake(error.to_string()))?;
                // The driver owns the socket for the connection's lifetime and
                // ends when the sender is dropped and the peer closes.
                tokio::spawn(async move {
                    if let Err(error) = connection.with_upgrades().await {
                        tracing::debug!(target: "gatel::upstream", %error, "connection closed");
                    }
                });
                Ok(Sender::Http1(sender))
            }
            UpstreamProtocol::Http2 => {
                let io_events = Arc::new(tokio::sync::Notify::new());
                let (sender, connection) = http2::handshake(DriverExecutor(io_events.clone()), io)
                    .await
                    .map_err(|error| CheckoutError::Handshake(error.to_string()))?;
                // Hyper's IO task processes SETTINGS independently of this
                // dispatch future. Read its current value at admission rather
                // than admitting against a stale sampled atomic.
                let shared = Arc::new(Mutex::new(Observation {
                    value: Some(Box::pin(connection)),
                    skipped: false,
                }));
                let reader = shared.clone();
                let remote_limit = Arc::new(move || {
                    reader
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .sample(|connection| connection.current_max_send_streams())
                });
                let changed = signals.changed.clone();
                let observer = signals.demand.observer();
                #[cfg(test)]
                let driver_polls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                #[cfg(test)]
                let polled = driver_polls.clone();
                tokio::spawn(async move {
                    let mut observed = 0;
                    let result = observer
                        .drive(
                            std::future::poll_fn(|cx| {
                                #[cfg(test)]
                                polled.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                // Poll outside the mutex: polling/dropping Hyper can
                                // release a request-body reservation into the pool.
                                let mut connection = shared
                                    .lock()
                                    .unwrap_or_else(|p| p.into_inner())
                                    .value
                                    .take()
                                    .expect("one driver owns the connection");
                                let result = connection.as_mut().poll(cx);
                                let limit = if result.is_ready() {
                                    0
                                } else {
                                    connection.current_max_send_streams()
                                };
                                let missed = if result.is_pending() {
                                    shared
                                        .lock()
                                        .unwrap_or_else(|p| p.into_inner())
                                        .restore(connection)
                                } else {
                                    // Close the dispatcher before waking pool waiters.
                                    drop(connection);
                                    false
                                };
                                // A checkout sampling during poll saw a conservative
                                // zero; it needs a wake even if SETTINGS did not change.
                                if missed || observed != limit || result.is_ready() {
                                    observed = limit;
                                    changed.notify_waiters();
                                }
                                result
                            }),
                            io_events,
                        )
                        .await;
                    if let Err(error) = result {
                        tracing::debug!(target: "gatel::upstream", %error, "connection closed");
                    }
                });
                Ok(Sender::Http2(Http2Sender {
                    inner: sender,
                    remote_limit,
                    #[cfg(test)]
                    driver_polls,
                }))
            }
        }
    }
}

async fn connect_with_budget<T>(
    budget: Duration,
    operation: impl std::future::Future<Output = Result<T, CheckoutError>>,
) -> Result<T, CheckoutError> {
    tokio::time::timeout(budget, operation)
        .await
        .unwrap_or(Err(CheckoutError::ConnectTimeout(budget)))
}

#[cfg(test)]
mod deadline_tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn address_family_fallback_shares_budget_and_skips_delay_on_failure() {
        let started = tokio::time::Instant::now();
        let budget = Duration::from_millis(100);
        let ready = || async { Ok::<_, ()>(4) };
        assert_eq!(
            super::race_families(async { Err(()) }, ready(), budget).await,
            Ok(4)
        );
        assert_eq!(started.elapsed(), Duration::ZERO);
        assert_eq!(
            super::race_families(std::future::pending(), ready(), budget).await,
            Ok(4)
        );
        assert_eq!(started.elapsed(), budget / 2);
        let slow = async {
            tokio::time::sleep(budget).await;
            Ok::<_, ()>(6)
        };
        assert_eq!(super::race_families(slow, async { Err(()) }, budget).await, Ok(6));
    }

    #[tokio::test(start_paused = true)]
    async fn idle_h2_connection_has_no_timer_or_executor_notification_feedback() {
        use http_body_util::{BodyExt, Empty};
        use hyper_util::rt::TokioExecutor;

        let (client, server) = tokio::io::duplex(8192);
        let peer = tokio::spawn(async move {
            let service = hyper::service::service_fn(|_: http::Request<hyper::body::Incoming>| async {
                Ok::<_, std::convert::Infallible>(http::Response::new(
                    Empty::<bytes::Bytes>::new()
                        .map_err(|never| match never {})
                        .boxed(),
                ))
            });
            let _ = hyper::server::conn::http2::Builder::new(TokioExecutor::new())
                .serve_connection(TokioIo::new(server), service)
                .await;
        });
        let pool = ConnectionPool::new(
            Default::default(),
            UpstreamProtocol::Http2,
            Default::default(),
            None,
        );
        let Sender::Http2(sender) = pool
            .handshake(TokioIo::new(client), &Default::default())
            .await
            .unwrap()
        else {
            unreachable!()
        };
        // Allow both drivers to consume the initial preface and SETTINGS/ACKs.
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        let polls = sender.driver_polls.load(std::sync::atomic::Ordering::Relaxed);
        tokio::time::advance(Duration::from_secs(60)).await;
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        assert_eq!(
            sender.driver_polls.load(std::sync::atomic::Ordering::Relaxed),
            polls,
            "a real idle Hyper connection must not have periodic or feedback wakeups"
        );
        drop(sender);
        peer.abort();
        let _ = peer.await;
    }

    #[test]
    fn observation_during_driver_poll_requires_a_wake_after_restore() {
        let mut observation = Observation {
            value: Some(7),
            skipped: false,
        };
        assert_eq!(observation.sample(|n| *n), StreamLimit::Known(7));
        let value = observation.value.take().unwrap();
        assert_eq!(observation.sample(|n| *n), StreamLimit::Polling);
        assert!(observation.restore(value));
        assert_eq!(observation.sample(|n| *n), StreamLimit::Known(7));
        let value = observation.value.take().unwrap();
        assert!(!observation.restore(value));
    }

    #[tokio::test(start_paused = true)]
    async fn successive_stages_share_one_budget() {
        let budget = Duration::from_secs(10);
        let started = tokio::time::Instant::now();
        let result = connect_with_budget(budget, async {
            tokio::time::sleep(Duration::from_secs(7)).await;
            tokio::time::sleep(Duration::from_secs(7)).await;
            Ok(())
        })
        .await;
        assert!(matches!(result, Err(CheckoutError::ConnectTimeout(d)) if d == budget));
        assert_eq!(started.elapsed(), budget);
    }

    #[tokio::test(start_paused = true)]
    async fn stalled_http2_handshake_is_cancelled_and_drops_transport() {
        // H2 must write its preface. A full, unread transport keeps that write
        // pending, unlike H1's locally constructed sender.
        let (client, mut server) = tokio::io::duplex(1);
        let pool = ConnectionPool::new(
            Default::default(),
            UpstreamProtocol::Http2,
            Default::default(),
            None,
        );
        let budget = Duration::from_secs(1);
        let result =
            connect_with_budget(budget, pool.handshake(TokioIo::new(client), &Default::default())).await;
        assert!(matches!(result, Err(CheckoutError::ConnectTimeout(_))));
        use tokio::io::AsyncReadExt;
        let mut bytes = Vec::new();
        tokio::time::timeout(budget, server.read_to_end(&mut bytes))
            .await
            .expect("cancelled handshake must close its transport")
            .unwrap();
    }
}
