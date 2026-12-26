//! One nonblocking budget per server across listeners and generations.
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering::SeqCst;

use gatel_observe::metrics::Listener;

#[derive(Default)]
pub(crate) struct Budgets {
    pub requests: Arc<Budget>,
    pub replay: Arc<Budget>,
}

impl Budgets {
    pub fn resize(&self, limits: &gatel_plan::Limits) {
        self.requests.limit.store(limits.max_requests.into(), SeqCst);
        self.replay.limit.store(limits.replay_memory.bytes(), SeqCst);
    }
}

#[derive(Default)]
pub(crate) struct Budget {
    limit: AtomicU64,
    used: AtomicU64,
}

impl Budget {
    pub fn reserve(self: &Arc<Self>, amount: u64) -> Option<Permit> {
        let mut previous = self.used.load(SeqCst);
        loop {
            let next = previous.checked_add(amount)?;
            if next > self.limit.load(SeqCst) {
                return None;
            }
            match self.used.compare_exchange_weak(previous, next, SeqCst, SeqCst) {
                Ok(_) => break,
                Err(actual) => previous = actual,
            }
        }
        let permit = Permit(self.clone(), amount);
        // A shrink can race the successful CAS. Roll back a stale admission.
        (previous + amount <= self.limit.load(SeqCst)).then_some(permit)
    }
}

pub(crate) struct Permit(Arc<Budget>, u64);
impl Drop for Permit {
    fn drop(&mut self) {
        self.0.used.fetch_sub(self.1, SeqCst);
    }
}

/// Resolved once per connection. Ordinary requests carry one local handle
/// without cloning the shared replay budget and listener on every exchange.
pub(crate) struct ProxyContext {
    pub preferred: Option<tokio::runtime::Id>,
    pub work: crate::connection_work::ConnectionWork,
    pub replay: Arc<Budget>,
    pub listener: Arc<Listener>,
}

pub(crate) struct Buffered(pub bytes::Bytes, pub Option<(Permit, Arc<Listener>)>);

impl AsRef<[u8]> for Buffered {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

impl Drop for Buffered {
    fn drop(&mut self) {
        if let Some((permit, metrics)) = &self.1 {
            metrics.replay_reserved.add(-(permit.1 as i64));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shrinking_preserves_reservations_until_the_last_clone_is_gone() {
        let budget = Arc::new(Budget::default());
        budget.limit.store(8, SeqCst);
        let metrics = Arc::new(Listener::default());
        let permit = budget.reserve(8).unwrap();
        metrics.replay_reserved.add(8);
        let bytes = bytes::Bytes::from_owner(Buffered(
            bytes::Bytes::from_static(b"12345678"),
            Some((permit, metrics.clone())),
        ));
        let clone = bytes.clone();
        drop(bytes);
        budget.limit.store(4, SeqCst);
        assert!(budget.reserve(1).is_none());
        assert_eq!(metrics.replay_reserved.get(), 8);
        drop(clone);
        assert_eq!(metrics.replay_reserved.get(), 0);
        assert!(budget.reserve(4).is_some());
        assert!(budget.reserve(5).is_none());
    }
}
