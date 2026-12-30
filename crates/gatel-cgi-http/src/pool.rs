//! Bounded idle connection pool for keep-alive network CGI transports (FastCGI).
use std::collections::VecDeque;
use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex, Weak};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use bytes::BytesMut;
use tokio::io::{AsyncRead, AsyncReadExt, ReadBuf};
use tokio::sync::Notify;
use tokio::task::AbortHandle;
use tokio::time::Instant;

use crate::Transport;

const MAX_IDLE_POOL_CAP: usize = 128;
const MAX_IDLE_AGE: Duration = Duration::from_secs(30);
pub(crate) const REPLAYABLE_BODY_LIMIT: u64 = 64 * 1024;

struct IdleEntry {
    stream: Box<dyn Transport>,
    parked_at: Instant,
    expires_at: Instant,
}

struct IdlePoolState {
    entries: VecDeque<IdleEntry>,
    reaper: Option<AbortHandle>,
    reaper_deadline: Option<Instant>,
}

pub(crate) struct IdlePool {
    max_idle: usize,
    state: Mutex<IdlePoolState>,
    reaper_wake: Arc<Notify>,
}

fn is_expired(entry: &IdleEntry, now: Instant, request_ttl: Duration) -> bool {
    now >= entry.expires_at || now.saturating_duration_since(entry.parked_at) >= request_ttl
}

impl IdlePool {
    pub(crate) fn new(concurrency: usize) -> Self {
        let max_idle = concurrency.clamp(1, MAX_IDLE_POOL_CAP);
        Self {
            max_idle,
            state: Mutex::new(IdlePoolState {
                entries: VecDeque::with_capacity(max_idle.min(16)),
                reaper: None,
                reaper_deadline: None,
            }),
            reaper_wake: Arc::new(Notify::new()),
        }
    }

    pub(crate) fn take(&self, request_idle_timeout: Duration) -> Option<Box<dyn Transport>> {
        let ttl = MAX_IDLE_AGE.min(request_idle_timeout);
        let now = Instant::now();
        let mut evicted = Vec::new();
        let chosen = {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            while state
                .entries
                .front()
                .is_some_and(|front| is_expired(front, now, ttl))
            {
                if let Some(expired) = state.entries.pop_front() {
                    evicted.push(expired.stream);
                }
            }
            let mut found = None;
            while let Some(mut entry) = state.entries.pop_back() {
                if is_expired(&entry, now, ttl) || !is_clean_idle(&mut entry.stream) {
                    evicted.push(entry.stream);
                    continue;
                }
                found = Some(entry.stream);
                break;
            }
            found
        };
        drop(evicted);
        chosen
    }

    pub(crate) fn put(self: &Arc<Self>, mut stream: Box<dyn Transport>, request_idle_timeout: Duration) {
        let ttl = MAX_IDLE_AGE.min(request_idle_timeout);
        if ttl.is_zero() || !is_clean_idle(&mut stream) {
            return;
        }
        let now = Instant::now();
        let expires_at = now + ttl;
        let mut evicted = Vec::new();
        let mut wake_reaper = false;
        {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            while state.entries.front().is_some_and(|front| now >= front.expires_at) {
                if let Some(expired) = state.entries.pop_front() {
                    evicted.push(expired.stream);
                }
            }
            while state.entries.len() >= self.max_idle {
                if let Some(oldest) = state.entries.pop_front() {
                    evicted.push(oldest.stream);
                }
            }
            state.entries.push_back(IdleEntry {
                stream,
                parked_at: now,
                expires_at,
            });
            let reaper_running = state.reaper.as_ref().is_some_and(|handle| !handle.is_finished());
            if !reaper_running {
                state.reaper = None;
                state.reaper_deadline = None;
                if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                    let weak = Arc::downgrade(self);
                    let wake = Arc::clone(&self.reaper_wake);
                    let join = runtime.spawn(reap_idle_loop(weak, wake));
                    state.reaper = Some(join.abort_handle());
                }
            } else if state
                .reaper_deadline
                .is_some_and(|deadline| expires_at < deadline)
            {
                wake_reaper = true;
            }
        }
        drop(evicted);
        if wake_reaper {
            self.reaper_wake.notify_one();
        }
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.state.lock().unwrap_or_else(|p| p.into_inner()).entries.len()
    }
}

impl Drop for IdlePool {
    fn drop(&mut self) {
        let state = self.state.get_mut().unwrap_or_else(|p| p.into_inner());
        if let Some(reaper) = state.reaper.take() {
            reaper.abort();
        }
    }
}

async fn reap_idle_loop(weak: Weak<IdlePool>, wake: Arc<Notify>) {
    loop {
        let notified = wake.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();

        let next_deadline = {
            let Some(pool) = weak.upgrade() else {
                return;
            };
            let mut evicted = Vec::new();
            let deadline = {
                let mut state = pool.state.lock().unwrap_or_else(|p| p.into_inner());
                let now = Instant::now();
                let count = state.entries.len();
                for _ in 0..count {
                    if let Some(mut entry) = state.entries.pop_front() {
                        if now >= entry.expires_at || !is_clean_idle(&mut entry.stream) {
                            evicted.push(entry.stream);
                        } else {
                            state.entries.push_back(entry);
                        }
                    }
                }
                let next = state.entries.iter().map(|entry| entry.expires_at).min();
                state.reaper_deadline = next;
                if next.is_none() {
                    state.reaper = None;
                }
                next
            };
            drop(evicted);
            drop(pool);
            deadline
        };

        let Some(deadline) = next_deadline else {
            return;
        };

        tokio::select! {
            _ = tokio::time::sleep_until(deadline) => {}
            _ = &mut notified => {}
        }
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

    #[test]
    fn new_and_zero_ttl_put_do_not_require_tokio_runtime() {
        let pool = Arc::new(IdlePool::new(4));
        let (client, _peer) = tokio::io::duplex(64);
        pool.put(Box::new(client), Duration::ZERO);
        assert_eq!(pool.len(), 0);
    }

    #[tokio::test]
    async fn bounded_pool_evicts_excess_dirty_and_closed_transports() {
        let pool = Arc::new(IdlePool::new(2));
        let ttl = Duration::from_secs(10);
        let (a_client, _a_peer) = tokio::io::duplex(64);
        let (b_client, _b_peer) = tokio::io::duplex(64);
        let (c_client, _c_peer) = tokio::io::duplex(64);
        pool.put(Box::new(a_client), ttl);
        pool.put(Box::new(b_client), ttl);
        pool.put(Box::new(c_client), ttl);
        assert_eq!(pool.len(), 2, "pool capacity must bound idle sockets");

        // Dirty transport with unread bytes is rejected on checkin.
        let (dirty_client, mut dirty_peer) = tokio::io::duplex(64);
        dirty_peer.write_all(b"x").await.unwrap();
        pool.put(Box::new(dirty_client), ttl);
        assert_eq!(pool.len(), 2);

        // Transport closed while parked is discarded on checkout.
        let _ = pool.take(ttl);
        let _ = pool.take(ttl);
        assert_eq!(pool.len(), 0);
        let (closing_client, closing_peer) = tokio::io::duplex(64);
        pool.put(Box::new(closing_client), ttl);
        assert_eq!(pool.len(), 1);
        drop(closing_peer);
        assert!(pool.take(ttl).is_none());
        assert_eq!(pool.len(), 0);
    }

    #[tokio::test]
    async fn idle_reaper_closes_expired_transports_without_checkout_and_drops_immediately() {
        let pool = Arc::new(IdlePool::new(4));
        let (short_client, mut short_peer) = tokio::io::duplex(64);
        pool.put(Box::new(short_client), Duration::from_millis(60));
        assert_eq!(pool.len(), 1);

        let mut probe = [0u8; 1];
        let n = tokio::time::timeout(Duration::from_millis(450), short_peer.read(&mut probe))
            .await
            .expect("expired idle transport must close without checkout")
            .unwrap();
        assert_eq!(n, 0, "peer must observe EOF when idle transport expires");
        assert_eq!(pool.len(), 0);

        // Park a long-TTL entry first so the reaper sleeps on a distant deadline,
        // then park a shorter-TTL entry to verify reaper wakeup rescheduling.
        let (long_client, mut long_peer) = tokio::io::duplex(64);
        pool.put(Box::new(long_client), Duration::from_secs(20));
        tokio::task::yield_now().await;

        let (earlier_client, mut earlier_peer) = tokio::io::duplex(64);
        pool.put(Box::new(earlier_client), Duration::from_millis(60));
        assert_eq!(pool.len(), 2);

        let n = tokio::time::timeout(Duration::from_millis(450), earlier_peer.read(&mut probe))
            .await
            .expect("earlier TTL entry must reschedule sleeping reaper")
            .unwrap();
        assert_eq!(n, 0);
        assert_eq!(pool.len(), 1);

        // Dropping Arc<IdlePool> before the long entry's TTL must immediately
        // abort the background sleeper and close remaining parked sockets.
        drop(pool);
        let n = tokio::time::timeout(Duration::from_millis(100), long_peer.read(&mut probe))
            .await
            .expect("dropping IdlePool must not wait for background reaper sleep")
            .unwrap();
        assert_eq!(n, 0);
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
