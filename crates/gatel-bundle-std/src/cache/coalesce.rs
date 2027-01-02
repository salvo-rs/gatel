//! Per-shard cold-miss request coalescing (singleflight) with bounded keys and waiters.
//!
//! One origin fill is elected leader per `(method_kind, namespace, scheme, host, target)`
//! while up to [`MAX_WAITERS`] concurrent followers await its publication or drop.
//! Each shard tracks at most [`MAX_KEYS_PER_SHARD`] distinct active flights at once:
//! arrivals for an already-tracked hot key still join as followers when the shard is
//! at capacity, whereas excess distinct cold-miss keys (and excess waiters) bypass
//! directly to the origin rather than growing the shard table or invalidation scan
//! without bound. RAII guards ensure leader cancellation, panic, or invalidation
//! releases slots and wakes followers at once.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::watch;

/// Number of coalescer shards, co-indexed with [`super::Store`].
pub(super) const SHARDS: usize = 16;

/// Maximum followers parked behind one in-flight cold-miss leader.
pub(super) const MAX_WAITERS: usize = 64;

/// Default maximum distinct active flight keys tracked per shard (`16 * 64 = 1024` total).
pub(super) const MAX_KEYS_PER_SHARD: usize = 64;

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
#[derive(Debug)]
pub(super) struct Coalescer {
    shards: [Mutex<HashMap<SlotKey, Arc<Flight>>>; SHARDS],
    max_keys_per_shard: usize,
    bypassed_key_budget: AtomicU64,
    bypassed_waiters: AtomicU64,
}

impl Default for Coalescer {
    fn default() -> Self {
        Self::with_max_keys_per_shard(MAX_KEYS_PER_SHARD)
    }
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
    pub fn with_max_keys_per_shard(max_keys_per_shard: usize) -> Self {
        Self {
            shards: Default::default(),
            max_keys_per_shard,
            bypassed_key_budget: AtomicU64::new(0),
            bypassed_waiters: AtomicU64::new(0),
        }
    }

    pub fn acquire(&self, shard: usize, key: FlightKey, is_get: bool) -> Role<'_> {
        let mut map = self.shards[shard].lock().unwrap_or_else(|p| p.into_inner());
        // Always check active flights before enforcing the shard key budget so
        // an already-tracked hot key continues to collapse followers (including
        // HEAD behind an active GET, whereas GET never waits behind a bodyless
        // HEAD fill) even when the shard's active-key budget is saturated.
        if !is_get {
            let get_slot = SlotKey {
                is_get: true,
                flight: key.clone(),
            };
            if let Some(existing) = map.get(&get_slot) {
                return self.try_follow(existing);
            }
        }
        let slot = SlotKey { is_get, flight: key };
        if let Some(existing) = map.get(&slot) {
            return self.try_follow(existing);
        }
        if map.len() >= self.max_keys_per_shard {
            drop(map);
            self.bypassed_key_budget.fetch_add(1, Ordering::Relaxed);
            return Role::Bypass;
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

    fn try_follow(&self, flight: &Arc<Flight>) -> Role<'static> {
        let mut current = flight.waiters.load(Ordering::Relaxed);
        loop {
            if current >= MAX_WAITERS {
                self.bypassed_waiters.fetch_add(1, Ordering::Relaxed);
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

    pub fn bypassed_key_budget(&self) -> u64 {
        self.bypassed_key_budget.load(Ordering::Relaxed)
    }

    pub fn bypassed_waiters(&self) -> u64 {
        self.bypassed_waiters.load(Ordering::Relaxed)
    }

    pub fn active_flights(&self) -> usize {
        self.shards
            .iter()
            .map(|shard| shard.lock().unwrap_or_else(|p| p.into_inner()).len())
            .sum()
    }

    #[cfg(test)]
    pub fn shard_active_flights(&self, shard: usize) -> usize {
        self.shards[shard].lock().unwrap_or_else(|p| p.into_inner()).len()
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
        assert_eq!(coalescer.bypassed_waiters(), 1);
        assert_eq!(coalescer.bypassed_key_budget(), 0);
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

    #[tokio::test]
    async fn key_budget_bounds_shard_table_while_admitting_hot_key_followers() {
        const CAP: usize = 4;
        let coalescer = Coalescer::with_max_keys_per_shard(CAP);

        let Role::Leader(hot_leader) = coalescer.acquire(0, flight_key("/hot"), true) else {
            panic!("hot key must lead");
        };
        let mut cold_leaders = Vec::new();
        for i in 0..(CAP - 1) {
            let Role::Leader(guard) = coalescer.acquire(0, flight_key(&format!("/pinned-{i}")), true) else {
                panic!("key within shard budget must lead");
            };
            cold_leaders.push(guard);
        }
        assert_eq!(coalescer.shard_active_flights(0), CAP);
        assert_eq!(coalescer.bypassed_key_budget(), 0);

        // Flood shard 0 with unique cold-miss keys (both GET and HEAD): every
        // excess distinct key must bypass without growing the shard table.
        for i in 0..128 {
            let is_get = i % 2 == 0;
            assert!(matches!(
                coalescer.acquire(0, flight_key(&format!("/flood-{i}")), is_get),
                Role::Bypass
            ));
            assert!(coalescer.shard_active_flights(0) <= CAP);
        }
        assert_eq!(coalescer.shard_active_flights(0), CAP);
        assert_eq!(coalescer.bypassed_key_budget(), 128);
        assert_eq!(coalescer.bypassed_waiters(), 0);

        // Even while shard 0 is 100% full, concurrent GET and HEAD arrivals for
        // the already-tracked hot key still join as followers without bypassing.
        let mut hot_followers = Vec::new();
        for i in 0..12 {
            let is_get = i % 3 != 0;
            let Role::Follower(follower) = coalescer.acquire(0, flight_key("/hot"), is_get) else {
                panic!("active hot key must admit followers even when shard key budget is full");
            };
            hot_followers.push(follower);
        }
        assert_eq!(coalescer.bypassed_key_budget(), 128);
        assert_eq!(coalescer.shard_active_flights(0), CAP);

        // Other shards retain independent key budgets.
        let Role::Leader(other_shard_leader) = coalescer.acquire(1, flight_key("/other-shard"), true) else {
            panic!("another shard must have its own key budget");
        };
        assert_eq!(coalescer.shard_active_flights(1), 1);

        drop(hot_leader);
        for follower in hot_followers {
            assert!(follower.wait(Duration::from_secs(1)).await);
        }
        assert_eq!(coalescer.shard_active_flights(0), CAP - 1);

        drop(other_shard_leader);
        drop(cold_leaders);
        assert_eq!(coalescer.active_flights(), 0);
    }

    #[tokio::test]
    async fn cancellation_and_invalidation_immediately_release_shard_key_budget() {
        let coalescer = Arc::new(Coalescer::with_max_keys_per_shard(2));

        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let c_task = Arc::clone(&coalescer);
        let aborted_leader = tokio::spawn(async move {
            let Role::Leader(_guard) = c_task.acquire(3, flight_key("/aborted"), true) else {
                panic!("expected leader for /aborted");
            };
            ready_tx.send(()).unwrap();
            std::future::pending::<()>().await;
        });
        ready_rx.await.unwrap();

        let Role::Leader(invalidated_leader) = coalescer.acquire(3, flight_key("/invalidated"), true) else {
            panic!("expected leader for /invalidated");
        };
        let Role::Follower(invalidated_follower) = coalescer.acquire(3, flight_key("/invalidated"), true)
        else {
            panic!("expected follower for /invalidated");
        };

        assert_eq!(coalescer.shard_active_flights(3), 2);
        assert!(matches!(
            coalescer.acquire(3, flight_key("/next-a"), true),
            Role::Bypass
        ));
        assert_eq!(coalescer.bypassed_key_budget(), 1);

        // Aborting the in-flight task drops its LeaderGuard and frees one key slot immediately.
        aborted_leader.abort();
        assert!(aborted_leader.await.unwrap_err().is_cancelled());
        assert_eq!(coalescer.shard_active_flights(3), 1);

        let Role::Leader(next_a) = coalescer.acquire(3, flight_key("/next-a"), true) else {
            panic!("cancelled leader must release shard key slot");
        };
        assert_eq!(coalescer.shard_active_flights(3), 2);
        assert!(matches!(
            coalescer.acquire(3, flight_key("/next-b"), true),
            Role::Bypass
        ));
        assert_eq!(coalescer.bypassed_key_budget(), 2);

        // Invalidation detaches `/invalidated` immediately even while `invalidated_leader` is still held.
        coalescer.invalidate(3, "http", "example.com", "/invalidated");
        assert!(invalidated_follower.wait(Duration::from_secs(1)).await);
        assert_eq!(coalescer.shard_active_flights(3), 1);

        let Role::Leader(next_b) = coalescer.acquire(3, flight_key("/next-b"), true) else {
            panic!("invalidation must immediately release shard key slot");
        };
        assert_eq!(coalescer.shard_active_flights(3), 2);

        drop(invalidated_leader);
        assert_eq!(coalescer.shard_active_flights(3), 2);
        drop(next_a);
        drop(next_b);
        assert_eq!(coalescer.active_flights(), 0);
    }

    #[tokio::test]
    async fn old_leader_drop_after_invalidation_preserves_re_elected_leader_for_same_key() {
        let coalescer = Coalescer::with_max_keys_per_shard(1);

        let Role::Leader(old_leader) = coalescer.acquire(0, flight_key("/item"), true) else {
            panic!("expected initial leader");
        };
        let Role::Follower(old_follower) = coalescer.acquire(0, flight_key("/item"), true) else {
            panic!("expected initial follower");
        };
        assert_eq!(coalescer.shard_active_flights(0), 1);

        // Invalidate detaches `old_leader` and wakes `old_follower`.
        coalescer.invalidate(0, "http", "example.com", "/item");
        assert!(old_follower.wait(Duration::from_secs(1)).await);
        assert_eq!(coalescer.shard_active_flights(0), 0);

        // While `old_leader` is still finishing in the background, a new leader
        // and follower arrive for the exact same key `/item`.
        let Role::Leader(new_leader) = coalescer.acquire(0, flight_key("/item"), true) else {
            panic!("expected re-elected leader after invalidation");
        };
        let Role::Follower(new_follower_1) = coalescer.acquire(0, flight_key("/item"), true) else {
            panic!("expected follower on re-elected leader");
        };
        assert_eq!(coalescer.shard_active_flights(0), 1);

        // Now the stale `old_leader` finally drops: it MUST NOT remove `new_leader`
        // from the shard table or wake `new_follower_1`.
        drop(old_leader);
        assert_eq!(coalescer.shard_active_flights(0), 1);

        let mut wait_1 = Box::pin(new_follower_1.wait(Duration::from_secs(1)));
        assert!(
            futures_util::poll!(&mut wait_1).is_pending(),
            "old leader drop must not wake the new flight's follower"
        );

        // Subsequent requests for `/item` still join `new_leader` as followers,
        // and shard 0's 1-key budget remains occupied by `new_leader`.
        let Role::Follower(new_follower_2) = coalescer.acquire(0, flight_key("/item"), true) else {
            panic!("new leader must still own the active slot for /item");
        };
        assert!(matches!(
            coalescer.acquire(0, flight_key("/other"), true),
            Role::Bypass
        ));
        assert_eq!(coalescer.bypassed_key_budget(), 1);

        drop(new_leader);
        assert!(wait_1.await);
        assert!(new_follower_2.wait(Duration::from_secs(1)).await);
        assert_eq!(coalescer.shard_active_flights(0), 0);
    }
}
