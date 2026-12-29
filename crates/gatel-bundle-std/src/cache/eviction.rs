//! Cross-shard weighted LRU eviction under the serialized `publish` slow path.

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::sync::atomic::Ordering;

use super::{Contents, Store};

impl Store {
    // Merge the heads of the per-shard LRU indexes. Hits can only advance
    // these positions while publication is serialized. Recheck a stale head
    // before evicting. The usual path holds at most two shards at once.
    pub(super) fn make_room(&self, own: usize, contents: &mut Contents, incoming: u64) {
        let fits = || self.bytes.load(Ordering::Acquire) <= self.max_bytes - incoming;
        if fits() {
            return;
        }
        let mut heads = BinaryHeap::with_capacity(self.contents.len());
        let head = |shard: &Contents| shard.lru.keys().next().copied();
        for i in 0..self.contents.len() {
            let first = if i == own {
                head(contents)
            } else {
                head(&self.lock(i))
            };
            if let Some(tick) = first {
                heads.push(Reverse((tick, i)));
            }
        }
        let mut stale = 0;
        while !fits() {
            // A small, constantly accessed cache may move every sampled head.
            // Guarantee progress after two stale passes by pinning the heads
            // just long enough to evict one copy. No other writer can nest locks.
            if stale >= self.contents.len() * 2 {
                let mut pinned: Vec<_> = (0..self.contents.len())
                    .filter(|&i| i != own)
                    .map(|i| self.lock(i))
                    .collect();
                let oldest = pinned
                    .iter_mut()
                    .map(|s| &mut **s)
                    .chain(std::iter::once(&mut *contents))
                    .filter_map(|shard| head(shard).map(|tick| (tick, shard)))
                    .min_by_key(|(tick, _)| *tick);
                if let Some((tick, shard)) = oldest
                    && !fits()
                {
                    self.evict(shard, tick);
                }
                stale = 0;
                continue;
            }
            let Some(Reverse((tick, i))) = heads.pop() else {
                break;
            };
            let mut other;
            let shard = if i == own {
                &mut *contents
            } else {
                other = self.lock(i);
                &mut *other
            };
            if head(shard) == Some(tick) && !fits() {
                self.evict(shard, tick);
                stale = 0;
            } else {
                stale += 1;
            }
            if let Some(next) = head(shard) {
                heads.push(Reverse((next, i)));
            }
        }
    }

    /// Pin all shards under `publish` if concurrent fast-path writers repeatedly
    /// claimed space released by `make_room`, guaranteeing bounded completion.
    pub(super) fn make_room_pinned(&self, own: usize, contents: &mut Contents, incoming: u64) {
        let mut pinned: Vec<_> = (0..self.contents.len())
            .filter(|&i| i != own)
            .map(|i| self.lock(i))
            .collect();
        while !self.try_reserve_bytes(incoming) {
            let oldest = pinned
                .iter_mut()
                .map(|s| &mut **s)
                .chain(std::iter::once(&mut *contents))
                .filter_map(|shard| shard.lru.keys().next().copied().map(|tick| (tick, shard)))
                .min_by_key(|(tick, _)| *tick);
            let Some((tick, shard)) = oldest else {
                unreachable!("pinned empty cache must admit any entry <= max_bytes");
            };
            self.evict(shard, tick);
        }
    }

    fn evict(&self, shard: &mut Contents, tick: u64) {
        let key = shard.lru.remove(&tick).unwrap();
        let copies = shard.held.get_mut(&key).unwrap();
        let position = copies.iter().position(|copy| copy.used == tick).unwrap();
        let old = copies.swap_remove(position);
        self.bytes.fetch_sub(old.weight, Ordering::AcqRel);
        self.evictions.fetch_add(1, Ordering::Relaxed);
        if copies.is_empty() {
            shard.held.remove(&key);
            shard.vary.remove(key.as_ref());
        }
    }
}
