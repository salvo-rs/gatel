//! Bounded idle connection pool for keep-alive network CGI transports (FastCGI).
use std::collections::VecDeque;
use std::io;
use std::pin::Pin;
use std::sync::Mutex;
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use bytes::{Bytes, BytesMut};
use tokio::io::{AsyncRead, AsyncReadExt, ReadBuf};

use crate::{ExchangeError, Transport};

const MAX_IDLE_POOL_CAP: usize = 128;
const MAX_IDLE_AGE: Duration = Duration::from_secs(30);
pub(crate) const REPLAYABLE_BODY_LIMIT: u64 = 64 * 1024;

struct IdleEntry {
    stream: Box<dyn Transport>,
    parked_at: Instant,
}

pub(crate) struct IdlePool {
    max_idle: usize,
    entries: Mutex<VecDeque<IdleEntry>>,
}

impl IdlePool {
    pub(crate) fn new(concurrency: usize) -> Self {
        let max_idle = concurrency.clamp(1, MAX_IDLE_POOL_CAP);
        Self {
            max_idle,
            entries: Mutex::new(VecDeque::with_capacity(max_idle.min(16))),
        }
    }

    pub(crate) fn take(&self, request_idle_timeout: Duration) -> Option<Box<dyn Transport>> {
        let ttl = MAX_IDLE_AGE.min(request_idle_timeout);
        let now = Instant::now();
        let mut entries = self.entries.lock().unwrap_or_else(|p| p.into_inner());
        while let Some(front) = entries.front() {
            if now.duration_since(front.parked_at) >= ttl {
                entries.pop_front();
            } else {
                break;
            }
        }
        while let Some(mut entry) = entries.pop_back() {
            if now.duration_since(entry.parked_at) >= ttl {
                continue;
            }
            if is_clean_idle(&mut entry.stream) {
                return Some(entry.stream);
            }
        }
        None
    }

    pub(crate) fn put(&self, mut stream: Box<dyn Transport>) {
        if !is_clean_idle(&mut stream) {
            return;
        }
        let mut entries = self.entries.lock().unwrap_or_else(|p| p.into_inner());
        while entries.len() >= self.max_idle {
            entries.pop_front();
        }
        entries.push_back(IdleEntry {
            stream,
            parked_at: Instant::now(),
        });
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.entries.lock().unwrap_or_else(|p| p.into_inner()).len()
    }
}

/// Non-blocking check that an idle transport has neither buffered trailing
/// bytes nor a pending peer close/error.
pub(crate) fn is_clean_idle<S: AsyncRead + Unpin + ?Sized>(stream: &mut S) -> bool {
    let mut probe = [0u8; 1];
    let mut buf = ReadBuf::new(&mut probe);
    let mut cx = Context::from_waker(Waker::noop());
    matches!(Pin::new(stream).poll_read(&mut cx, &mut buf), Poll::Pending)
}

/// Read a small (`<= 64 KiB`) framed request body once before attempting an
/// idle keep-alive socket so an untransmitted write or idempotent stale-socket
/// close before any response byte can reconnect cleanly without losing the upload.
pub(crate) async fn prefetch_small_input(
    mut input: Box<dyn AsyncRead + Unpin + Send>,
    length: u64,
    deadline: tokio::time::Instant,
    idle_timeout: Duration,
) -> Result<Bytes, ExchangeError> {
    let cap = usize::try_from(length).map_err(|_| ExchangeError::Failed)?;
    let mut buf = BytesMut::with_capacity(cap);
    let mut chunk = [0u8; 8192];
    let mut remaining = cap;
    while remaining > 0 {
        let want = remaining.min(chunk.len());
        let read = bounded_read(deadline, idle_timeout, input.read(&mut chunk[..want])).await?;
        if read == 0 {
            return Err(ExchangeError::Failed);
        }
        buf.extend_from_slice(&chunk[..read]);
        remaining -= read;
    }
    if bounded_read(deadline, idle_timeout, input.read(&mut chunk[..1])).await? != 0 {
        return Err(ExchangeError::Failed);
    }
    Ok(buf.freeze())
}

async fn bounded_read<F>(
    deadline: tokio::time::Instant,
    idle: Duration,
    future: F,
) -> Result<usize, ExchangeError>
where
    F: std::future::Future<Output = io::Result<usize>>,
{
    let limit = deadline.min(tokio::time::Instant::now() + idle);
    tokio::time::timeout_at(limit, future)
        .await
        .map_err(|_| ExchangeError::Timeout)?
        .map_err(|_| ExchangeError::Failed)
}

#[cfg(test)]
mod tests {
    use tokio::io::AsyncWriteExt;

    use super::*;

    #[tokio::test]
    async fn bounded_pool_evicts_excess_dirty_and_closed_transports() {
        let pool = IdlePool::new(2);
        let (a_client, _a_peer) = tokio::io::duplex(64);
        let (b_client, _b_peer) = tokio::io::duplex(64);
        let (c_client, _c_peer) = tokio::io::duplex(64);
        pool.put(Box::new(a_client));
        pool.put(Box::new(b_client));
        pool.put(Box::new(c_client));
        assert_eq!(pool.len(), 2, "pool capacity must bound idle sockets");

        // Dirty transport with unread bytes is rejected on checkin.
        let (dirty_client, mut dirty_peer) = tokio::io::duplex(64);
        dirty_peer.write_all(b"x").await.unwrap();
        pool.put(Box::new(dirty_client));
        assert_eq!(pool.len(), 2);

        // Transport closed while parked is discarded on checkout.
        let _ = pool.take(Duration::from_secs(10));
        let _ = pool.take(Duration::from_secs(10));
        assert_eq!(pool.len(), 0);
        let (closing_client, closing_peer) = tokio::io::duplex(64);
        pool.put(Box::new(closing_client));
        assert_eq!(pool.len(), 1);
        drop(closing_peer);
        assert!(pool.take(Duration::from_secs(10)).is_none());
        assert_eq!(pool.len(), 0);
    }
}
