//! Snapshot ages of outstanding response bodies, only when delivery tracking is enabled.
//! Coalesce starts by monotonic second. One entry per occupied second, regardless of traffic.
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

#[derive(Debug, Default)]
pub struct Ages {
    origin: OnceLock<Instant>,
    counts: Mutex<BTreeMap<u64, u64>>,
}

pub struct Active(Arc<Ages>, u64);

impl Ages {
    fn now(&self) -> u64 {
        self.origin.get_or_init(Instant::now).elapsed().as_secs()
    }

    pub fn begin(self: &Arc<Self>) -> Active {
        self.at(self.now())
    }

    fn at(self: &Arc<Self>, second: u64) -> Active {
        *self.counts.lock().unwrap().entry(second).or_default() += 1;
        Active(self.clone(), second)
    }

    pub(crate) fn snapshot(&self) -> [u64; 4] {
        self.counts_at(self.now())
    }

    fn counts_at(&self, now: u64) -> [u64; 4] {
        let mut bins = [0; 4];
        for (&start, &count) in self.counts.lock().unwrap().iter() {
            let bin = match now.saturating_sub(start) {
                0 => 0,
                1..=9 => 1,
                10..=59 => 2,
                _ => 3,
            };
            bins[bin] += count;
        }
        bins
    }
}

impl Drop for Active {
    fn drop(&mut self) {
        let mut counts = self.0.counts.lock().unwrap();
        let n = counts.get_mut(&self.1).unwrap();
        *n -= 1;
        if *n == 0 {
            counts.remove(&self.1);
        }
    }
}

#[test]
fn cancellation_removes_only_its_body_and_empty_seconds_are_reclaimed() {
    let ages = Arc::new(Ages::default());
    let a = ages.at(1);
    let b = ages.at(1);
    let c = ages.at(55);
    assert_eq!(ages.counts_at(55), [1, 0, 2, 0]);
    drop(b);
    assert_eq!(ages.counts_at(61), [0, 1, 0, 1]);
    drop((a, c));
    assert!(ages.counts.lock().unwrap().is_empty());
}
