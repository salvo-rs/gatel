//! What is held, and what is thrown away to make room.
//!
//! In memory, bounded by bytes rather than by entries, because a bound on
//! entries is not a bound on anything: a thousand entries is a megabyte or a
//! gigabyte depending on what was cached.
//!
//! The state lives here rather than in the handler because a cache is exactly
//! the kind of thing a reload must not empty. Reformatting a configuration
//! file, or changing a header somewhere else, would otherwise send every
//! request to the origin at once.

use std::collections::{BTreeMap, HashMap};
use std::hash::{BuildHasher, RandomState};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;

/// What a request is looked up by, before `Vary` is taken into account.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Key {
    pub method: String,
    pub namespace: String,
    pub scheme: String,
    pub host: String,
    pub target: String,
}

impl Key {
    pub fn new(method: &http::Method, scheme: &str, host: &str, target: &str) -> Self {
        Self {
            method: method.as_str().to_string(),
            namespace: String::new(),
            scheme: scheme.to_owned(),
            // Case-insensitive, so `Example.com` and `example.com` are one
            // entry rather than two copies of the same page.
            host: host.to_ascii_lowercase(),
            target: target.to_string(),
        }
    }
}

/// One stored response.
#[derive(Debug, Clone)]
pub struct Entry {
    pub status: u16,
    pub headers: http::HeaderMap,
    pub body: Bytes,
    pub stored: Instant,
    pub ttl: Duration,
    /// Corrected initial age from Date, Age, and downstream response delay.
    pub age_on_arrival: Duration,
}

impl Entry {
    pub fn age(&self) -> Duration {
        self.stored.elapsed()
    }

    pub fn is_fresh(&self) -> bool {
        self.current_age() < self.ttl
    }

    pub fn current_age(&self) -> Duration {
        self.age_on_arrival.saturating_add(self.age())
    }

    /// Roughly what this costs to hold. Headers are counted because a response
    /// with a hundred of them is not free just because its body is empty.
    fn weight(&self, key: &Key, signature: &str, vary: &[String]) -> u64 {
        let headers: usize = self
            .headers
            .iter()
            .map(|(name, value)| name.as_str().len() + value.len() + 64)
            .sum();
        // Logical retained-data charge, not an exact allocator/RSS reading.
        // Nonzero base bounds even zero-body/header entries. Charge duplicated
        // map keys and per-variant metadata conservatively for every copy.
        let keys =
            key.method.len() + key.namespace.len() + key.scheme.len() + key.host.len() + key.target.len();
        256u64
            .saturating_add(self.body.len() as u64)
            .saturating_add(headers as u64)
            .saturating_add((keys as u64).saturating_mul(2))
            .saturating_add(signature.len() as u64)
            .saturating_add(vary.iter().map(|name| name.len() as u64 + 24).sum::<u64>())
    }
}

/// A stored response together with the request headers it was chosen by.
#[derive(Debug)]
struct Held {
    identity: Arc<()>,
    entry: Entry,
    weight: u64,
    /// Which `Vary` signature this copy answers.
    signature: String,
    /// When it was last handed out, for eviction.
    used: u64,
}

pub(super) struct Observed {
    key: Key,
    signature: String,
    identity: Arc<()>,
}

pub(super) struct Retirement<'a> {
    store: &'a Store,
    observed: Option<Observed>,
}

impl Drop for Retirement<'_> {
    fn drop(&mut self) {
        if let Some(observed) = self.observed.take() {
            self.store.discard_observed(observed);
        }
    }
}

#[derive(Debug, Default)]
struct Contents {
    held: HashMap<Arc<Key>, Vec<Held>>,
    lru: BTreeMap<u64, Arc<Key>>,
    vary: HashMap<Key, Vec<String>>,
    // Only active fills need an identity. Invalidation removes it, so a new
    // fill for the same URI cannot be mistaken for an older attempt.
    pending: HashMap<Arc<Resource>, usize>,
}

#[derive(Debug, Hash, PartialEq, Eq)]
struct Resource {
    scheme: String,
    host: String,
    target: String,
}

impl Resource {
    fn of(key: &Key) -> Self {
        Self {
            scheme: key.scheme.clone(),
            host: key.host.clone(),
            target: key.target.clone(),
        }
    }

    fn matches(&self, key: &Key) -> bool {
        self.scheme == key.scheme && self.host == key.host && self.target == key.target
    }
}

pub(super) struct Revision<'a> {
    store: &'a Store,
    resource: Arc<Resource>,
}

impl Drop for Revision<'_> {
    fn drop(&mut self) {
        let mut contents = self.store.lock(self.store.shard(
            &self.resource.scheme,
            &self.resource.host,
            &self.resource.target,
        ));
        if let std::collections::hash_map::Entry::Occupied(mut entry) =
            contents.pending.entry(Arc::clone(&self.resource))
            && Arc::ptr_eq(entry.key(), &self.resource)
        {
            *entry.get_mut() -= 1;
            if *entry.get() == 0 {
                entry.remove();
            }
        }
    }
}

impl Contents {
    fn track<'a>(&mut self, store: &'a Store, key: &Key) -> Revision<'a> {
        let entry = self.pending.entry(Arc::new(Resource::of(key)));
        let resource = Arc::clone(entry.key());
        *entry.or_default() += 1;
        Revision { store, resource }
    }
}

/// The shared store, which outlives any generation that uses it.
#[derive(Debug)]
pub struct Store {
    pub(super) fills: Arc<super::fill::Budget>,
    pub(super) coalesce: super::coalesce::Coalescer,
    /// Every copy of a resource, by base key and then by `Vary` signature.
    ///
    /// Two levels because `Vary` is a property of the *response*: the headers
    /// a request must match on are not known until a response for that
    /// resource has been seen once.
    contents: [Mutex<Contents>; 16],
    hash: RandomState,
    // Serializes cross-shard eviction on the slow path (`publish -> shard`).
    // Fits reserve bytes via atomic CAS under a single shard lock.
    publish: Mutex<()>,
    /// Stored payload/header bytes, bounded by `max_bytes`.
    bytes: AtomicU64,
    max_bytes: u64,
    clock: AtomicU64,
    pub hits: AtomicU64,
    pub misses: AtomicU64,
    pub evictions: AtomicU64,
}

impl Store {
    fn shard(&self, scheme: &str, host: &str, target: &str) -> usize {
        self.hash.hash_one((scheme, host, target)) as usize % self.contents.len()
    }

    pub(super) fn index(&self, key: &Key) -> usize {
        self.shard(&key.scheme, &key.host, &key.target)
    }

    fn lock(&self, index: usize) -> std::sync::MutexGuard<'_, Contents> {
        self.contents[index].lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Lightweight presence check without touching hit/miss counters.
    pub(super) fn may_have(&self, key: &Key) -> bool {
        let contents = self.lock(self.index(key));
        if contents.held.contains_key(key) {
            return true;
        }
        if key.method == "HEAD" {
            let mut get_key = key.clone();
            get_key.method = "GET".to_owned();
            return contents.held.contains_key(&get_key);
        }
        false
    }

    pub(super) fn observe(&self, key: &Key, headers: &http::HeaderMap) -> Option<Observed> {
        let contents = self.lock(self.index(key));
        let signature = signature(headers, contents.vary.get(key)?);
        let copy = contents
            .held
            .get(key)?
            .iter()
            .find(|copy| copy.signature == signature)?;
        Some(Observed {
            key: key.clone(),
            signature,
            identity: copy.identity.clone(),
        })
    }

    pub(super) fn retire_on_drop(&self, observed: Option<Observed>) -> Retirement<'_> {
        Retirement {
            store: self,
            observed,
        }
    }

    fn discard_observed(&self, observed: Observed) {
        let mut contents = self.lock(self.index(&observed.key));
        let Some(copies) = contents.held.get_mut(&observed.key) else {
            return;
        };
        let Some(index) = copies.iter().position(|copy| {
            copy.signature == observed.signature && Arc::ptr_eq(&copy.identity, &observed.identity)
        }) else {
            return;
        };
        let old = copies.remove(index);
        self.bytes.fetch_sub(old.weight, Ordering::AcqRel);
        if copies.is_empty() {
            contents.held.remove(&observed.key);
            contents.vary.remove(&observed.key);
        }
        contents.lru.remove(&old.used);
        contents.pending.remove(&Resource::of(&observed.key));
    }

    pub fn new(max_bytes: u64) -> Self {
        Self::with_coalesce_max_keys_per_shard(max_bytes, super::coalesce::MAX_KEYS_PER_SHARD)
    }

    /// Construct a store with an explicit per-shard active coalescing key budget.
    pub fn with_coalesce_max_keys_per_shard(max_bytes: u64, max_keys_per_shard: usize) -> Self {
        Self {
            fills: Arc::new(super::fill::Budget::new(max_bytes)),
            coalesce: super::coalesce::Coalescer::with_max_keys_per_shard(max_keys_per_shard),
            contents: Default::default(),
            hash: RandomState::new(),
            publish: Mutex::new(()),
            bytes: AtomicU64::new(0),
            max_bytes,
            clock: AtomicU64::new(0),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            evictions: AtomicU64::new(0),
        }
    }

    /// Transfer the payload to the fill budget before releasing retained
    /// capacity. Without space for validation, discard the stale copy.
    pub(super) fn take_stale(
        &self,
        key: &Key,
        headers: &http::HeaderMap,
    ) -> Option<(Revision<'_>, Entry, super::fill::Reservation)> {
        let mut contents = self.lock(self.index(key));
        let signature = signature(headers, contents.vary.get(key)?);
        let copies = contents.held.get_mut(key)?;
        let index = copies
            .iter()
            .position(|copy| copy.signature == signature && !copy.entry.is_fresh())?;
        let held = copies.remove(index);
        let fill = self.fills.reserve(held.entry.body.len() as u64);
        self.bytes.fetch_sub(held.weight, Ordering::AcqRel);
        if copies.is_empty() {
            contents.held.remove(key);
            contents.vary.remove(key);
        }
        contents.lru.remove(&held.used);
        let fill = fill?;
        Some((contents.track(self, key), held.entry, fill))
    }

    #[cfg(test)]
    pub fn vary_for(&self, key: &Key) -> Option<Vec<String>> {
        self.lock(self.index(key)).vary.get(key).cloned()
    }

    /// A fresh entry for this key and signature, if there is one.
    ///
    /// A stale entry is dropped as it is found: keeping it would only mean
    /// holding bytes nobody may be served.
    #[cfg(test)]
    pub fn get(&self, key: &Key, signature: &str) -> Option<Entry> {
        self.lookup(key, |_| signature.to_owned(), |_| true)
    }

    pub fn get_matching(
        &self,
        key: &Key,
        headers: &http::HeaderMap,
        accepts: impl FnMut(&Entry) -> bool,
    ) -> Option<Entry> {
        self.lookup(key, |vary| signature(headers, vary), accepts)
    }

    fn lookup(
        &self,
        key: &Key,
        signature_for: impl FnOnce(&[String]) -> String,
        mut accepts: impl FnMut(&Entry) -> bool,
    ) -> Option<Entry> {
        let mut contents = self.lock(self.index(key));
        let Contents { held, vary, lru, .. } = &mut *contents;
        let signature = signature_for(vary.get(key).map(Vec::as_slice).unwrap_or_default());
        let Some(copies) = held.get_mut(key) else {
            self.misses.fetch_add(1, Ordering::Relaxed);
            return None;
        };

        let mut freed = 0;
        copies.retain(|copy| {
            if copy.entry.is_fresh() {
                return true;
            }
            freed += copy.weight;
            lru.remove(&copy.used);
            false
        });
        if freed > 0 {
            self.bytes.fetch_sub(freed, Ordering::AcqRel);
        }

        let now = self.clock.fetch_add(1, Ordering::Relaxed);
        let found = copies
            .iter_mut()
            .find(|copy| copy.signature == signature && accepts(&copy.entry))
            .map(|copy| {
                let indexed = lru.remove(&copy.used).expect("each copy has an LRU position");
                lru.insert(now, indexed);
                copy.used = now;
                copy.entry.clone()
            });
        if copies.is_empty() {
            held.remove(key);
            // And forget what it varied on. The byte budget counts bodies, so
            // it does not bound this map: without the removal, a gateway
            // serving pages that expire keeps one entry per URL it has ever
            // seen, for as long as the process runs.
            vary.remove(key);
        }
        drop(contents);

        match found {
            Some(entry) => {
                self.hits.fetch_add(1, Ordering::Relaxed);
                Some(entry)
            }
            None => {
                self.misses.fetch_add(1, Ordering::Relaxed);
                None
            }
        }
    }

    /// Keep a response, replacing any copy with the same signature.
    #[cfg(test)]
    pub fn put(&self, key: Key, signature: String, vary: Vec<String>, entry: Entry) {
        self.put_if_current(self.revision(&key), key, signature, vary, entry);
    }

    pub(super) fn revision(&self, key: &Key) -> Revision<'_> {
        self.lock(self.index(key)).track(self, key)
    }

    /// Invalidate all method and variant copies, including in-flight fills.
    pub fn invalidate(&self, key: &Key) {
        let index = self.index(key);
        let mut contents = self.lock(index);
        let resource = Resource::of(key);
        contents.pending.remove(&resource);
        let mut freed = 0;
        let Contents { held, lru, .. } = &mut *contents;
        held.retain(|candidate, copies| {
            if resource.matches(candidate) {
                for copy in copies {
                    freed += copy.weight;
                    lru.remove(&copy.used);
                }
                false
            } else {
                true
            }
        });
        contents.vary.retain(|candidate, _| !resource.matches(candidate));
        if freed > 0 {
            self.bytes.fetch_sub(freed, Ordering::AcqRel);
        }
        drop(contents);
        self.coalesce
            .invalidate(index, &key.scheme, &key.host, &key.target);
    }

    #[cfg(test)]
    fn put_if_current(
        &self,
        revision: Revision<'_>,
        key: Key,
        signature: String,
        vary: Vec<String>,
        entry: Entry,
    ) -> bool {
        self.put_guarded(&revision, key, signature, vary, entry, false)
    }

    fn can_publish(
        contents: &Contents,
        revision: &Revision<'_>,
        key: &Key,
        signature: &str,
        vary: &[String],
        only_if_absent: bool,
    ) -> bool {
        if !revision.resource.matches(key)
            || !contents
                .pending
                .get_key_value(&revision.resource)
                .is_some_and(|(active, _)| Arc::ptr_eq(active, &revision.resource))
        {
            return false;
        }
        !(only_if_absent
            && (contents.vary.get(key).is_some_and(|old| old != vary)
                || contents
                    .held
                    .get(key)
                    .is_some_and(|copies| copies.iter().any(|copy| copy.signature == signature))))
    }

    fn superseded_weight(contents: &Contents, key: &Key, signature: &str, changed: bool) -> u64 {
        contents.held.get(key).map_or(0, |copies| {
            copies
                .iter()
                .filter(|copy| changed || copy.signature == signature)
                .map(|copy| copy.weight)
                .sum()
        })
    }

    fn remove_superseded(contents: &mut Contents, key: &Key, signature: &str, changed: bool) -> u64 {
        let mut freed = 0;
        let Contents { held, lru, .. } = contents;
        if let Some(copies) = held.get_mut(key) {
            copies.retain(|copy| {
                if !changed && copy.signature != signature {
                    return true;
                }
                freed += copy.weight;
                lru.remove(&copy.used);
                false
            });
        }
        freed
    }

    fn try_reserve_bytes(&self, need: u64) -> bool {
        if need == 0 {
            return true;
        }
        let mut current = self.bytes.load(Ordering::Acquire);
        loop {
            let Some(next) = current.checked_add(need) else {
                return false;
            };
            if next > self.max_bytes {
                return false;
            }
            match self
                .bytes
                .compare_exchange_weak(current, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => return true,
                Err(actual) => current = actual,
            }
        }
    }

    fn insert_held(
        &self,
        contents: &mut Contents,
        key: Key,
        signature: String,
        vary: Vec<String>,
        entry: Entry,
        weight: u64,
    ) {
        contents.vary.insert(key.clone(), vary);
        let now = self.clock.fetch_add(1, Ordering::Relaxed);
        let key = contents
            .held
            .get_key_value(&key)
            .map(|(existing, _)| Arc::clone(existing))
            .unwrap_or_else(|| Arc::new(key));
        contents.lru.insert(now, Arc::clone(&key));
        contents.held.entry(key).or_default().push(Held {
            identity: Arc::new(()),
            entry,
            weight,
            signature,
            used: now,
        });
    }

    pub(super) fn put_guarded(
        &self,
        revision: &Revision<'_>,
        key: Key,
        signature: String,
        vary: Vec<String>,
        entry: Entry,
        only_if_absent: bool,
    ) -> bool {
        let weight = entry.weight(&key, &signature, &vary);
        if weight > self.max_bytes {
            // Nothing to do but refuse: making room for it would empty the
            // whole cache for one response.
            return false;
        }

        // Fast path: lock only the target shard and adjust `self.bytes` via
        // atomic fetch_sub / CAS when no cross-shard eviction is needed.
        let index = self.index(&key);
        let mut contents = self.lock(index);
        if !Self::can_publish(&contents, revision, &key, &signature, &vary, only_if_absent) {
            return false;
        }
        let changed = contents.vary.get(&key).is_some_and(|old| old != &vary);
        let freed = Self::superseded_weight(&contents, &key, &signature, changed);
        if weight <= freed {
            let delta = freed - weight;
            if delta > 0 {
                self.bytes.fetch_sub(delta, Ordering::AcqRel);
            }
            Self::remove_superseded(&mut contents, &key, &signature, changed);
            self.insert_held(&mut contents, key, signature, vary, entry, weight);
            return true;
        }
        if self.try_reserve_bytes(weight - freed) {
            Self::remove_superseded(&mut contents, &key, &signature, changed);
            self.insert_held(&mut contents, key, signature, vary, entry, weight);
            return true;
        }
        // Slow path: drop the shard lock before acquiring `publish` so lock
        // ordering (`publish -> shard`) is never inverted.
        drop(contents);

        let _publisher = self.publish.lock().unwrap_or_else(|p| p.into_inner());
        let mut contents = self.lock(index);
        if !Self::can_publish(&contents, revision, &key, &signature, &vary, only_if_absent) {
            return false;
        }
        let changed = contents.vary.get(&key).is_some_and(|old| old != &vary);
        let freed = Self::remove_superseded(&mut contents, &key, &signature, changed);
        if freed > 0 {
            self.bytes.fetch_sub(freed, Ordering::AcqRel);
        }
        for _ in 0..2 {
            self.make_room(index, &mut contents, weight);
            if self.try_reserve_bytes(weight) {
                self.insert_held(&mut contents, key, signature, vary, entry, weight);
                return true;
            }
        }
        self.make_room_pinned(index, &mut contents, weight);
        self.insert_held(&mut contents, key, signature, vary, entry, weight);
        true
    }

    pub fn held_bytes(&self) -> u64 {
        self.bytes.load(Ordering::Relaxed)
    }

    pub fn len(&self) -> usize {
        (0..self.contents.len()).map(|i| self.lock(i).lru.len()).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// How many resources the store remembers a `Vary` list for.
    ///
    /// Exposed because it is the one thing here that the byte budget does not
    /// bound, so it is the one thing that needs watching.
    pub fn remembered_resources(&self) -> usize {
        (0..self.contents.len()).map(|i| self.lock(i).vary.len()).sum()
    }

    /// Number of cold-miss requests that bypassed coalescing because their
    /// shard's active flight-key table was at capacity.
    pub fn coalesce_bypassed_key_budget(&self) -> u64 {
        self.coalesce.bypassed_key_budget()
    }

    /// Number of cold-miss requests that bypassed coalescing because an active
    /// flight already had the maximum number of parked followers.
    pub fn coalesce_bypassed_waiters(&self) -> u64 {
        self.coalesce.bypassed_waiters()
    }

    /// Current number of active coalesced flights across all shards.
    pub fn coalesce_active_flights(&self) -> usize {
        self.coalesce.active_flights()
    }
}

/// The signature a request has for a given `Vary` list.
///
/// A header the request does not send is recorded as absent rather than
/// skipped, so "no Accept-Encoding" and "Accept-Encoding: gzip" cannot collide.
pub fn signature(headers: &http::HeaderMap, vary: &[String]) -> String {
    if vary.is_empty() {
        return String::new();
    }
    let mut hasher = gatel_model::Hasher::new();
    hasher.update_str("cache-vary-v2");
    hasher.update_u64(vary.len() as u64);
    for name in vary {
        hasher.update_str(name);
        let values = headers.get_all(name.as_str());
        hasher.update_u64(values.iter().count() as u64);
        for value in values {
            hasher.update_bytes(value.as_bytes());
        }
    }
    hasher.finish().to_string()
}

#[path = "eviction.rs"]
mod eviction;
#[cfg(test)]
#[path = "eviction_tests.rs"]
mod eviction_tests;
#[cfg(test)]
#[path = "store_tests.rs"]
mod store_tests;
