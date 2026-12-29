//! Bounded idle connection pool for keep-alive network CGI transports (FastCGI).
use std::collections::VecDeque;
use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use bytes::BytesMut;
use tokio::io::{AsyncRead, AsyncReadExt, ReadBuf};

use crate::Transport;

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

/// Capture up to `length + 1` request body bytes while streaming live input to
/// a pooled keep-alive transport, so early backend responses never wait for a
/// stalled upload and retryable stale-socket failures can replay any prefix
/// already consumed followed by the remaining unread stream.
struct SharedReplayInput {
    inner: Option<Box<dyn AsyncRead + Unpin + Send>>,
    captured: BytesMut,
    max_capture: usize,
    truncated: bool,
    failed: bool,
}

pub(crate) struct ReplayBuffer {
    shared: Arc<Mutex<SharedReplayInput>>,
}

impl ReplayBuffer {
    pub(crate) fn new(input: Box<dyn AsyncRead + Unpin + Send>, length: u64) -> Self {
        debug_assert!(length <= REPLAYABLE_BODY_LIMIT);
        let max_capture = usize::try_from(length).unwrap_or(0).saturating_add(1);
        Self {
            shared: Arc::new(Mutex::new(SharedReplayInput {
                inner: Some(input),
                captured: BytesMut::new(),
                max_capture,
                truncated: false,
                failed: false,
            })),
        }
    }

    pub(crate) fn reader(&self) -> RecordingReader {
        RecordingReader {
            shared: Arc::clone(&self.shared),
        }
    }

    pub(crate) fn into_retry_input(self) -> Option<Box<dyn AsyncRead + Unpin + Send>> {
        let mut guard = self.shared.lock().unwrap_or_else(|p| p.into_inner());
        if guard.truncated || guard.failed {
            return None;
        }
        let inner = guard.inner.take()?;
        let captured = guard.captured.split().freeze();
        Some(Box::new(AsyncReadExt::chain(io::Cursor::new(captured), inner)))
    }
}

pub(crate) struct RecordingReader {
    shared: Arc<Mutex<SharedReplayInput>>,
}

impl AsyncRead for RecordingReader {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        let mut guard = self.shared.lock().unwrap_or_else(|p| p.into_inner());
        let before = buf.filled().len();
        let Some(inner) = guard.inner.as_mut() else {
            return Poll::Ready(Ok(()));
        };
        let poll = Pin::new(inner).poll_read(cx, buf);
        match &poll {
            Poll::Ready(Ok(())) => {
                if let Some(added) = buf.filled().get(before..)
                    && !added.is_empty()
                {
                    let room = guard.max_capture.saturating_sub(guard.captured.len());
                    let take = room.min(added.len());
                    if take > 0 {
                        guard.captured.extend_from_slice(&added[..take]);
                    }
                    if added.len() > room {
                        guard.truncated = true;
                    }
                }
            }
            Poll::Ready(Err(_)) => {
                guard.failed = true;
            }
            Poll::Pending => {}
        }
        poll
    }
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

    #[tokio::test]
    async fn replay_buffer_chains_captured_prefix_with_live_remainder_and_preserves_overrun_byte() {
        let (reader, mut writer) = tokio::io::duplex(64);
        let replay = ReplayBuffer::new(Box::new(reader), 8);
        let mut first_attempt = replay.reader();

        writer.write_all(b"abc").await.unwrap();
        let mut partial = [0u8; 3];
        first_attempt.read_exact(&mut partial).await.unwrap();
        assert_eq!(&partial, b"abc");
        drop(first_attempt);

        let mut retry = replay
            .into_retry_input()
            .expect("partial read must be replayable");
        writer.write_all(b"defgh").await.unwrap();
        drop(writer);
        let mut full = Vec::new();
        retry.read_to_end(&mut full).await.unwrap();
        assert_eq!(full, b"abcdefgh");

        // Reading `length + 1` bytes remains replayable so protocol trailing-byte
        // checks still observe an over-long stream; exceeding `length + 1` disables replay.
        let replay_plus_one = ReplayBuffer::new(Box::new(io::Cursor::new(b"12345".to_vec())), 4);
        let mut r1 = replay_plus_one.reader();
        let mut five = [0u8; 5];
        r1.read_exact(&mut five).await.unwrap();
        drop(r1);
        let mut retry_five = replay_plus_one
            .into_retry_input()
            .expect("length + 1 must remain replayable");
        let mut out = Vec::new();
        retry_five.read_to_end(&mut out).await.unwrap();
        assert_eq!(out, b"12345");

        let truncated = ReplayBuffer::new(Box::new(io::Cursor::new(b"123456".to_vec())), 4);
        let mut r2 = truncated.reader();
        let mut six = [0u8; 6];
        r2.read_exact(&mut six).await.unwrap();
        drop(r2);
        assert!(truncated.into_retry_input().is_none());
    }
}
