//! Per-shard cold-miss request coalescing (singleflight) with bounded waiters.
//!
//! One origin fill is elected leader per `(method_kind, namespace, scheme, host, target)`
//! while up to [`MAX_WAITERS`] concurrent followers await its publication or drop.
//! Excess waiters bypass directly to the origin rather than queueing without bound,
//! and RAII guards ensure leader cancellation or panic wakes followers at once.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::watch;

/// Maximum followers parked behind one in-flight cold-miss leader.
pub(super) const MAX_WAITERS: usize = 64;

/// Resource identity within an execution namespace, independent of `Vary`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct FlightKey {
    pub namespace: String,
    pub scheme: String,
    pub host: String,
    pub target: String,
}

impl FlightKey {
    pub fn of(key: &super::store::Key) -> Self {
        Self {
            namespace: key.namespace.clone(),
            scheme: key.scheme.clone(),
            host: key.host.clone(),
            target: key.target.clone(),
        }
    }

    fn matches_resource(&self, scheme: &str, host: &str, target: &str) -> bool {
        self.scheme == scheme && self.host == host && self.target == target
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct SlotKey {
    is_get: bool,
    flight: FlightKey,
}

#[derive(Debug)]
struct Flight {
    waiters: AtomicUsize,
    tx: watch::Sender<bool>,
}

/// Sharded table of active cold-miss flights, co-indexed with [`super::Store`].
#[derive(Debug, Default)]
pub(super) struct Coalescer {
    shards: [Mutex<HashMap<SlotKey, Arc<Flight>>>; 16],
}

pub(super) enum Role<'a> {
    Leader(LeaderGuard<'a>),
    Follower(FollowerGuard),
    Bypass,
}

/// RAII guard held by the elected origin-fill leader.
///
/// Dropping this guard — whether after publishing into `Store`, refusing to
/// store an uncacheable response, timing out, or aborting mid-stream — removes
/// the flight from its shard and wakes all followers immediately.
pub(super) struct LeaderGuard<'a> {
    coalescer: &'a Coalescer,
    shard: usize,
    slot: SlotKey,
    flight: Arc<Flight>,
}

impl Drop for LeaderGuard<'_> {
    fn drop(&mut self) {
        let mut map = self.coalescer.shards[self.shard]
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if map
            .get(&self.slot)
            .is_some_and(|active| Arc::ptr_eq(active, &self.flight))
        {
            map.remove(&self.slot);
        }
        drop(map);
        let _ = self.flight.tx.send(true);
    }
}

/// RAII guard held by a waiting follower so cancelled or timed-out waiters
/// release their waiter slot promptly.
pub(super) struct FollowerGuard {
    flight: Arc<Flight>,
    rx: watch::Receiver<bool>,
}

impl FollowerGuard {
    /// Wait up to `budget` for the leader to finish or be invalidated.
    /// Returns `true` if the flight completed within `budget`, `false` on timeout.
    pub async fn wait(mut self, budget: Duration) -> bool {
        if budget.is_zero() {
            return false;
        }
        let done = async {
            if *self.rx.borrow_and_update() {
                return;
            }
            let _ = self.rx.changed().await;
        };
        tokio::time::timeout(budget, done).await.is_ok()
    }
}

impl Drop for FollowerGuard {
    fn drop(&mut self) {
        self.flight.waiters.fetch_sub(1, Ordering::Relaxed);
    }
}

impl Coalescer {
    pub fn acquire(&self, shard: usize, key: FlightKey, is_get: bool) -> Role<'_> {
        let mut map = self.shards[shard].lock().unwrap_or_else(|p| p.into_inner());
        // A HEAD request can join an in-flight GET for the same resource,
        // whereas a GET request never waits behind a bodyless HEAD fill.
        if !is_get {
            let get_slot = SlotKey {
                is_get: true,
                flight: key.clone(),
            };
            if let Some(existing) = map.get(&get_slot) {
                return Self::try_follow(existing);
            }
        }
        let slot = SlotKey { is_get, flight: key };
        if let Some(existing) = map.get(&slot) {
            return Self::try_follow(existing);
        }
        let (tx, _rx) = watch::channel(false);
        let flight = Arc::new(Flight {
            waiters: AtomicUsize::new(0),
            tx,
        });
        map.insert(slot.clone(), Arc::clone(&flight));
        Role::Leader(LeaderGuard {
            coalescer: self,
            shard,
            slot,
            flight,
        })
    }

    fn try_follow(flight: &Arc<Flight>) -> Role<'static> {
        let mut current = flight.waiters.load(Ordering::Relaxed);
        loop {
            if current >= MAX_WAITERS {
                return Role::Bypass;
            }
            match flight.waiters.compare_exchange_weak(
                current,
                current + 1,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => {
                    return Role::Follower(FollowerGuard {
                        flight: Arc::clone(flight),
                        rx: flight.tx.subscribe(),
                    });
                }
                Err(actual) => current = actual,
            }
        }
    }

    /// Detach and wake any active flights for an invalidated `(scheme, host, target)`.
    pub fn invalidate(&self, shard: usize, scheme: &str, host: &str, target: &str) {
        let mut removed = Vec::new();
        {
            let mut map = self.shards[shard].lock().unwrap_or_else(|p| p.into_inner());
            map.retain(|slot, flight| {
                if slot.flight.matches_resource(scheme, host, target) {
                    removed.push(Arc::clone(flight));
                    false
                } else {
                    true
                }
            });
        }
        for flight in removed {
            let _ = flight.tx.send(true);
        }
    }

    #[cfg(test)]
    pub fn active_flights(&self) -> usize {
        self.shards
            .iter()
            .map(|shard| shard.lock().unwrap_or_else(|p| p.into_inner()).len())
            .sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flight_key(target: &str) -> FlightKey {
        FlightKey {
            namespace: "ns".into(),
            scheme: "http".into(),
            host: "example.com".into(),
            target: target.into(),
        }
    }

    #[tokio::test]
    async fn waiter_cap_bypasses_excess_and_cancelled_waiter_frees_slot() {
        let coalescer = Coalescer::default();
        let Role::Leader(leader) = coalescer.acquire(0, flight_key("/hot"), true) else {
            panic!("first caller must lead");
        };
        let mut followers = Vec::new();
        for _ in 0..MAX_WAITERS {
            let Role::Follower(follower) = coalescer.acquire(0, flight_key("/hot"), true) else {
                panic!("within cap must follow");
            };
            followers.push(follower);
        }
        assert!(matches!(
            coalescer.acquire(0, flight_key("/hot"), true),
            Role::Bypass
        ));
        // Dropping one follower frees a slot for the next arrival.
        followers.pop();
        let Role::Follower(replacement) = coalescer.acquire(0, flight_key("/hot"), true) else {
            panic!("dropped follower must release its slot");
        };
        drop(leader);
        assert!(replacement.wait(Duration::from_secs(1)).await);
        for follower in followers {
            assert!(follower.wait(Duration::from_secs(1)).await);
        }
        assert_eq!(coalescer.active_flights(), 0);
    }

    #[tokio::test]
    async fn leader_panic_unwinds_guard_and_wakes_followers() {
        let coalescer = Arc::new(Coalescer::default());
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let c1 = Arc::clone(&coalescer);
        let leader_task = tokio::spawn(async move {
            let Role::Leader(_guard) = c1.acquire(1, flight_key("/panic"), true) else {
                panic!("expected leader");
            };
            ready_tx.send(()).unwrap();
            tokio::task::yield_now().await;
            panic!("simulated leader failure");
        });
        ready_rx.await.unwrap();
        let Role::Follower(follower) = coalescer.acquire(1, flight_key("/panic"), true) else {
            panic!("expected follower");
        };
        assert!(leader_task.await.unwrap_err().is_panic());
        assert!(follower.wait(Duration::from_secs(1)).await);
        assert_eq!(coalescer.active_flights(), 0);
    }
}
