//! `rate-limit`: bound how often one client may ask.
//!
//! The first directive with state that outlives a generation. Its buckets are
//! declared through the state binding rather than kept in a global, which is
//! what makes the reload rules apply to them: raising the limit keeps every
//! client's current allowance, and changing what is counted does not.

use std::collections::{BTreeSet, HashMap};
use std::net::IpAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gatel_macros::FromNode;
use gatel_model::{Code, Diagnostics, FromNode as _, Hasher, Node};
use gatel_plugin_runtime::{Directive, DirectiveConfig, DirectiveMeta, DirectiveState, Phase, Scopes};
use salvo_core::http::{Request, Response, StatusCode};
use salvo_core::{Depot, FlowCtrl, Handler, async_trait};

/// What identifies a client.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Key {
    /// The canonical client address, as the trusted-proxy policy decided it.
    Ip,
    Header(String),
    Cookie(String),
    /// Everything together: a limit on the route rather than on a client.
    Route,
}

impl Key {
    fn describe(&self) -> String {
        match self {
            Key::Ip => "ip".into(),
            Key::Header(name) => format!("header:{name}"),
            Key::Cookie(name) => format!("cookie:{name}"),
            Key::Route => "route".into(),
        }
    }

    fn parse(raw: &str) -> Result<Self, String> {
        match raw {
            "ip" => Ok(Key::Ip),
            "route" => Ok(Key::Route),
            other => match other.split_once(':') {
                Some(("header", name)) if !name.is_empty() => Ok(Key::Header(name.to_ascii_lowercase())),
                Some(("cookie", name)) if !name.is_empty() => Ok(Key::Cookie(name.to_string())),
                _ => Err(format!(
                    "unknown rate limit key `{other}`; use `ip`, `route`, `header:name` or `cookie:name`"
                )),
            },
        }
    }

    /// What to count this request against, or `None` when the request carries
    /// nothing to identify it by.
    fn extract(&self, request: &Request, client_ip: Option<IpAddr>) -> Option<String> {
        match self {
            Key::Ip => client_ip.map(|ip| ip.to_string()),
            Key::Route => Some(String::new()),
            Key::Header(name) => request
                .headers()
                .get(name.as_str())
                .and_then(|value| value.to_str().ok())
                .map(str::to_string),
            Key::Cookie(name) => {
                let header = request.headers().get(http::header::COOKIE)?.to_str().ok()?;
                header.split(';').find_map(|pair| {
                    let (key, value) = pair.split_once('=')?;
                    (key.trim() == name).then(|| value.trim().to_string())
                })
            }
        }
    }
}

#[derive(Debug, FromNode)]
struct Fields {
    #[gatel(prop)]
    max: u32,
    #[gatel(prop)]
    window: Duration,
    #[gatel(prop, default = String::from("ip"))]
    key: String,
    /// How many distinct clients to remember. A bound is required, or a client
    /// choosing its own key could grow the table without limit.
    #[gatel(prop, default = 100_000)]
    max_keys: u32,
}

#[derive(Debug)]
pub struct Config {
    max: u32,
    window: Duration,
    key: Key,
    max_keys: u32,
}

impl DirectiveConfig for Config {
    fn hash_into(&self, hasher: &mut Hasher) {
        hasher.update_u64(self.max as u64);
        hasher.update_duration(self.window);
        hasher.update_str(&self.key.describe());
        hasher.update_u64(self.max_keys as u64);
    }

    fn state_compatibility(&self) -> Option<gatel_model::Fingerprint> {
        // A table-capacity change explicitly resets this state. The ordinary
        // binding diff reports an incompatible restart; a failed candidate cannot change the
        // live table. Raising only the token allowance still preserves counts.
        let mut compatibility = Hasher::new();
        compatibility.update_str(&self.key.describe());
        compatibility.update_duration(self.window);
        compatibility.update_u64(self.max_keys as u64);
        Some(compatibility.finish())
    }

    fn state(&self) -> Option<DirectiveState> {
        let max_keys = self.max_keys as usize;
        Some(DirectiveState::new(self.state_compatibility()?, move || {
            Arc::new(Buckets::new(max_keys))
        }))
    }

    fn build(&self, cx: gatel_plugin_runtime::BuildContext<'_>) -> Result<Arc<dyn Handler>, String> {
        let buckets: Arc<Buckets> = cx.state("the rate limit's buckets")?;
        Ok(Arc::new(RateLimitHandler {
            buckets,
            max: self.max,
            window: self.window,
            key: self.key.clone(),
        }))
    }

    fn describe(&self) -> String {
        format!(
            "rate-limit {} per {:?} by {} (max-keys={}, capacity changes reset counts)",
            self.max,
            self.window,
            self.key.describe(),
            self.max_keys
        )
    }
}

pub struct RateLimit;

impl Directive for RateLimit {
    fn meta(&self) -> &DirectiveMeta {
        // A guard: it rejects, so it belongs with the other rejections and
        // ahead of anything that would do work on the request.
        static META: DirectiveMeta = DirectiveMeta::middleware("rate-limit", Phase::Guard, Scopes::BOTH)
            .with_effects(&[gatel_plugin_runtime::Effect::ConsumeQuota]);
        &META
    }

    fn decode(&self, node: &Node, diagnostics: &mut Diagnostics) -> Option<Arc<dyn DirectiveConfig>> {
        let fields = Fields::from_node(node, diagnostics)?;
        if fields.max == 0 {
            diagnostics.push(
                gatel_model::Diagnostic::error(
                    Code::InvalidValue,
                    node.origin.clone(),
                    "`max` must be at least 1",
                )
                .with_help("to refuse everything, use `respond status=403` instead"),
            );
            return None;
        }
        if fields.window.is_zero() {
            diagnostics.error(
                Code::InvalidValue,
                node.origin.clone(),
                "`window` must be positive",
            );
            return None;
        }
        if fields.max_keys == 0 {
            diagnostics.error(
                Code::InvalidValue,
                node.origin.clone(),
                "`max-keys` must be at least 1",
            );
            return None;
        }
        let key = match Key::parse(&fields.key) {
            Ok(key) => key,
            Err(message) => {
                diagnostics.error(Code::InvalidValue, node.origin.clone(), message);
                return None;
            }
        };
        Some(Arc::new(Config {
            max: fields.max,
            window: fields.window,
            key,
            max_keys: fields.max_keys,
        }))
    }
}

/// One client's allowance.
///
/// A token bucket rather than a fixed window: a fixed window lets a client send
/// twice the limit across a boundary, and a client that paces itself should
/// never be refused.
#[derive(Debug)]
struct Bucket {
    key: Arc<str>,
    /// Available allowance in millionths of a token.
    tokens: u64,
    last: Instant,
}

const SCALE: u64 = 1_000_000;

impl Bucket {
    /// The first instant at which forgetting this bucket cannot change its allowance.
    fn full_at(&self, capacity: u64, window: Duration) -> Option<Instant> {
        let missing = u128::from(capacity.saturating_sub(self.tokens));
        let capacity = u128::from(capacity);
        let window = window.as_nanos();
        // Divide before multiplying so even Duration::MAX fits.
        let nanos = (window / capacity) * missing + ((window % capacity) * missing).div_ceil(capacity);
        let delay = Duration::new((nanos / 1_000_000_000) as u64, (nanos % 1_000_000_000) as u32);
        self.last.checked_add(delay)
    }
}

#[derive(Debug)]
struct PreviousPolicy {
    capacity: u64,
    window: Duration,
    deadlines: BTreeSet<(Instant, usize)>,
}

#[derive(Debug, Default)]
struct Table {
    clients: HashMap<Arc<str>, usize>,
    buckets: Vec<Bucket>,
    by_use: BTreeSet<(Instant, usize)>,
    by_refill: BTreeSet<(Instant, usize)>,
    refill_policy: Option<(u64, Duration)>,
    previous: Option<PreviousPolicy>,
}

impl Table {
    fn index(&mut self, slot: usize, capacity: u64, window: Duration) {
        let bucket = &mut self.buckets[slot];
        self.by_use.insert((bucket.last, slot));
        if let Some(other) = &mut self.previous
            && let Some(at) = bucket.full_at(other.capacity, other.window)
        {
            other.deadlines.insert((at, slot));
        }
        if let Some(full_at) = bucket.full_at(capacity, window) {
            self.by_refill.insert((full_at, slot));
        }
    }

    fn unindex(&mut self, slot: usize) {
        let bucket = &self.buckets[slot];
        self.by_use.remove(&(bucket.last, slot));
        if let Some(other) = &mut self.previous
            && let Some(at) = bucket.full_at(other.capacity, other.window)
        {
            other.deadlines.remove(&(at, slot));
        }
        let (capacity, window) = self.refill_policy.expect("indexed policy");
        if let Some(full_at) = bucket.full_at(capacity, window) {
            self.by_refill.remove(&(full_at, slot));
        }
    }
}

/// Every client's allowance, bounded in size.
#[derive(Debug)]
pub struct Buckets {
    inner: Mutex<Table>,
    max_keys: usize,
    /// Number of active allowances evicted to admit a new client.
    evictions: AtomicU64,
}

impl Buckets {
    fn new(max_keys: usize) -> Self {
        Self {
            inner: Mutex::new(Table::default()),
            max_keys,
            evictions: AtomicU64::new(0),
        }
    }

    /// Take one token. Returns how long to wait when there is none.
    fn take(&self, key: &str, max: u32, window: Duration) -> Result<u32, Duration> {
        let mut table = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        self.take_at(&mut table, key, max, window, Instant::now())
    }

    fn take_at(
        &self,
        table: &mut Table,
        key: &str,
        max: u32,
        window: Duration,
        now: Instant,
    ) -> Result<u32, Duration> {
        let capacity = max as u64 * SCALE;
        let per_nano = capacity as f64 / window.as_nanos().max(1) as f64;
        // Overlapping generations can use different allowances for the same table. Only
        // rebuild the refill ordering when an eviction actually needs the new policy.
        let policy = (capacity, window);
        let mut indexed = *table.refill_policy.get_or_insert(policy);
        let existing = table.clients.get(key).copied();
        if indexed != policy && table.buckets.len() == self.max_keys && existing.is_none() {
            // Keep exactly one alternate ordering while generations overlap.
            // Both refer to the same tokens, last-use index and key limit.
            let deadlines = match table.previous.take() {
                Some(other) if (other.capacity, other.window) == policy => other.deadlines,
                _ => table
                    .buckets
                    .iter()
                    .enumerate()
                    .filter_map(|(slot, bucket)| bucket.full_at(capacity, window).map(|at| (at, slot)))
                    .collect(),
            };
            table.previous = Some(PreviousPolicy {
                capacity: indexed.0,
                window: indexed.1,
                deadlines: std::mem::replace(&mut table.by_refill, deadlines),
            });
            indexed = policy;
            table.refill_policy = Some(policy);
        }
        let slot = if let Some(slot) = existing {
            table.unindex(slot);
            slot
        } else {
            let key: Arc<str> = Arc::from(key);
            let bucket = Bucket {
                key: key.clone(),
                tokens: capacity,
                last: now,
            };
            let slot = if table.buckets.len() == self.max_keys {
                let refilled = table.by_refill.first().filter(|(at, _)| *at <= now);
                let &(_, slot) = refilled.unwrap_or_else(|| table.by_use.first().expect("full table"));
                if refilled.is_none() {
                    self.evictions.fetch_add(1, Ordering::Relaxed);
                }
                table.unindex(slot);
                table.clients.remove(&table.buckets[slot].key);
                table.buckets[slot] = bucket;
                slot
            } else {
                table.buckets.push(bucket);
                table.buckets.len() - 1
            };
            table.clients.insert(key, slot);
            slot
        };
        let bucket = &mut table.buckets[slot];
        let elapsed = now.duration_since(bucket.last).as_nanos() as f64;
        bucket.tokens = (bucket.tokens as f64 + elapsed * per_nano).min(capacity as f64) as u64;
        bucket.last = now;

        let result = if bucket.tokens >= SCALE {
            bucket.tokens -= SCALE;
            Ok((bucket.tokens / SCALE) as u32)
        } else {
            let missing = (SCALE - bucket.tokens) as f64;
            Err(Duration::from_nanos((missing / per_nano).ceil() as u64))
        };
        table.index(slot, indexed.0, indexed.1);
        result
    }

    pub fn tracked(&self) -> usize {
        self.inner.lock().unwrap_or_else(|p| p.into_inner()).clients.len()
    }

    pub fn evictions(&self) -> u64 {
        self.evictions.load(Ordering::Relaxed)
    }
}

struct RateLimitHandler {
    buckets: Arc<Buckets>,
    max: u32,
    window: Duration,
    key: Key,
}

#[async_trait]
impl Handler for RateLimitHandler {
    async fn handle(
        &self,
        request: &mut Request,
        depot: &mut Depot,
        response: &mut Response,
        ctrl: &mut FlowCtrl,
    ) {
        let client_ip =
            gatel_plugin_runtime::RequestContext::get(depot).and_then(|context| context.client_ip);
        let Some(key) = self.key.extract(request, client_ip) else {
            // Nothing to count against. Refusing is the only safe answer: the
            // alternative is an unlimited lane for anyone who omits the header.
            crate::generated(depot);
            response.status_code(StatusCode::BAD_REQUEST);
            let _ = response.write_body("400 this route requires an identifying header\n");
            ctrl.skip_rest();
            return;
        };

        match self.buckets.take(&key, self.max, self.window) {
            Ok(remaining) => {
                // Per-request quota headers must not be stored by a downstream
                // cache or overwritten when it replays a previous response.
                ctrl.call_next(request, depot, response).await;
                add_header(response, "x-ratelimit-limit", &self.max.to_string());
                add_header(response, "x-ratelimit-remaining", &remaining.to_string());
            }
            Err(wait) => {
                let seconds = wait.as_secs().max(1);
                crate::generated(depot);
                response.status_code(StatusCode::TOO_MANY_REQUESTS);
                add_header(response, "retry-after", &seconds.to_string());
                add_header(response, "x-ratelimit-limit", &self.max.to_string());
                add_header(response, "x-ratelimit-remaining", "0");
                let _ = response.write_body("429 too many requests\n");
                ctrl.skip_rest();
            }
        }
    }
}

fn add_header(response: &mut Response, name: &'static str, value: &str) {
    if let Ok(value) = http::HeaderValue::from_str(value) {
        response
            .headers_mut()
            .insert(http::HeaderName::from_static(name), value);
    }
}

#[cfg(test)]
mod tests {
    use gatel_model::{Origin, Value};

    use super::*;

    /// A context with nothing in it, for a directive that needs nothing.
    fn empty_context() -> gatel_plugin_runtime::BuildContext<'static> {
        gatel_plugin_runtime::BuildContext {
            log_sinks: None,
            secrets: Default::default(),
            blocking: gatel_plugin_runtime::blocking::Executor::process_default(),
            telemetry: crate::testing::telemetry(),
            upstreams: crate::testing::no_upstreams(),
            root: std::path::Path::new("."),
            state: None,
        }
    }
    fn origin() -> Origin {
        Origin::synthetic("test")
    }

    fn decode(node: Node) -> (Option<Arc<dyn DirectiveConfig>>, Diagnostics) {
        let mut diagnostics = Diagnostics::new();
        let config = RateLimit.decode(&node, &mut diagnostics);
        (config, diagnostics)
    }

    fn node(max: i64, window: &str) -> Node {
        Node::new("rate-limit", origin())
            .with_prop("max", Value::int(max, origin()))
            .with_prop("window", Value::string(window, origin()))
    }

    #[test]
    fn a_limit_needs_both_a_count_and_a_window() {
        let (config, diagnostics) = decode(node(10, "1m"));
        assert!(!diagnostics.has_errors(), "{diagnostics}");
        assert!(config.unwrap().describe().starts_with("rate-limit 10"));

        let bare = Node::new("rate-limit", origin()).with_prop("max", Value::int(10, origin()));
        assert!(decode(bare).0.is_none(), "a limit without a window means nothing");
    }

    #[test]
    fn a_limit_of_zero_points_at_the_directive_that_means_it() {
        let (config, diagnostics) = decode(node(0, "1m"));
        assert!(config.is_none());
        assert!(
            diagnostics
                .iter()
                .next()
                .unwrap()
                .help
                .as_deref()
                .unwrap()
                .contains("respond")
        );
    }

    #[test]
    fn a_key_capacity_of_zero_is_rejected_instead_of_silently_clamped() {
        let (config, diagnostics) = decode(node(10, "1m").with_prop("max-keys", Value::int(0, origin())));
        assert!(config.is_none());
        assert!(diagnostics.to_string().contains("`max-keys` must be at least 1"));
    }

    #[test]
    fn keys_cover_the_forms_an_operator_needs() {
        assert_eq!(Key::parse("ip").unwrap(), Key::Ip);
        assert_eq!(Key::parse("route").unwrap(), Key::Route);
        assert_eq!(
            Key::parse("header:X-Api-Key").unwrap(),
            Key::Header("x-api-key".into())
        );
        assert_eq!(
            Key::parse("cookie:session").unwrap(),
            Key::Cookie("session".into())
        );
        assert!(Key::parse("header:").is_err());
        assert!(Key::parse("nonsense").is_err());
    }

    #[test]
    fn the_allowance_is_spent_and_then_refused() {
        let buckets = Buckets::new(16);
        let window = Duration::from_secs(60);
        for expected in (0..3).rev() {
            assert_eq!(buckets.take("client", 3, window), Ok(expected));
        }
        assert!(
            buckets.take("client", 3, window).is_err(),
            "the fourth request is over the limit"
        );
    }

    #[test]
    fn the_allowance_refills_over_time_rather_than_in_a_jump() {
        let buckets = Buckets::new(16);
        // 10 per 100ms: one token every 10ms.
        let window = Duration::from_millis(100);
        for _ in 0..10 {
            assert!(buckets.take("client", 10, window).is_ok());
        }
        assert!(buckets.take("client", 10, window).is_err());

        std::thread::sleep(Duration::from_millis(25));
        assert!(
            buckets.take("client", 10, window).is_ok(),
            "some allowance should have returned"
        );
        assert!(buckets.take("client", 10, window).is_ok());
    }

    #[test]
    fn clients_are_counted_separately() {
        let buckets = Buckets::new(16);
        let window = Duration::from_secs(60);
        assert!(buckets.take("a", 1, window).is_ok());
        assert!(buckets.take("a", 1, window).is_err());
        assert!(
            buckets.take("b", 1, window).is_ok(),
            "one client must not spend another's allowance"
        );
    }

    #[test]
    fn the_table_cannot_grow_without_bound() {
        let buckets = Buckets::new(8);
        let window = Duration::from_secs(60);
        for index in 0..100 {
            let _ = buckets.take(&format!("client-{index}"), 5, window);
        }
        assert!(buckets.tracked() <= 8, "tracked {}", buckets.tracked());
        assert!(buckets.evictions() > 0, "filling the table should be visible");
    }

    #[test]
    fn a_full_table_evicts_only_the_least_recently_used_active_client() {
        let buckets = Buckets::new(3);
        let mut table = buckets.inner.lock().unwrap();
        let start = Instant::now();
        let mut take = |key, ms| {
            buckets.take_at(
                &mut table,
                key,
                1,
                Duration::from_secs(60),
                start + Duration::from_millis(ms),
            )
        };
        assert!(take("a", 0).is_ok());
        assert!(take("b", 1).is_ok());
        assert!(take("c", 2).is_ok());
        assert!(take("a", 3).is_err());
        assert!(take("new", 4).is_ok());
        assert!(take("a", 5).is_err());
        assert!(take("c", 6).is_err());
        assert!(!table.clients.contains_key("b"));
        assert_eq!(buckets.evictions(), 1);
        assert_eq!(
            (table.clients.len(), table.by_use.len(), table.by_refill.len()),
            (3, 3, 3)
        );
    }

    #[test]
    fn a_refilled_client_is_reclaimed_before_an_older_active_client() {
        let buckets = Buckets::new(2);
        let mut table = buckets.inner.lock().unwrap();
        let start = Instant::now();
        let window = Duration::from_secs(4);
        let mut take =
            |key, ms| buckets.take_at(&mut table, key, 4, window, start + Duration::from_millis(ms));
        for _ in 0..4 {
            assert!(take("busy", 0).is_ok());
        }
        assert!(take("idle", 1).is_ok());
        assert!(take("new", 1001).is_ok());
        assert!(table.clients.contains_key("busy"));
        assert!(!table.clients.contains_key("idle"));
        assert_eq!(buckets.evictions(), 0);
    }

    #[test]
    fn a_compatible_allowance_change_recomputes_refill_deadlines() {
        let buckets = Buckets::new(2);
        let mut table = buckets.inner.lock().unwrap();
        let start = Instant::now();
        let window = Duration::from_secs(4);
        for _ in 0..4 {
            buckets.take_at(&mut table, "busy", 4, window, start).unwrap();
        }
        buckets
            .take_at(&mut table, "idle", 4, window, start + Duration::from_millis(1))
            .unwrap();
        // With a capacity of eight, the newer client's three tokens need 2.5 seconds to refill.
        buckets
            .take_at(&mut table, "new", 8, window, start + Duration::from_secs(2))
            .unwrap();
        assert!(!table.clients.contains_key("busy"));
        assert!(table.clients.contains_key("idle"));
        assert_eq!(buckets.evictions(), 1);
    }

    #[test]
    fn overlapping_limits_reuse_two_coherent_refill_indexes() {
        let buckets = Buckets::new(16);
        let mut table = buckets.inner.lock().unwrap();
        let now = Instant::now();
        let window = Duration::from_secs(4);
        for i in 0..200 {
            let max = if i % 2 == 0 { 3 } else { 8 };
            let at = now + Duration::from_millis(i * 40);
            let _ = buckets.take_at(&mut table, &format!("key{i}"), max, window, at);
            let _ = buckets.take_at(&mut table, &format!("key{i}"), max, window, at);
            if i > 17 {
                let expected = |capacity| {
                    table
                        .buckets
                        .iter()
                        .enumerate()
                        .filter_map(|(slot, b)| b.full_at(capacity, window).map(|t| (t, slot)))
                        .collect::<BTreeSet<_>>()
                };
                assert_eq!(table.by_refill, expected(u64::from(max) * SCALE));
                let other = table.previous.as_ref().unwrap();
                assert_eq!(other.deadlines, expected(other.capacity));
                assert_eq!(table.clients.len(), 16);
            }
        }
    }

    #[test]
    fn the_wait_it_reports_is_long_enough_to_succeed() {
        let buckets = Buckets::new(16);
        let window = Duration::from_millis(200);
        assert!(buckets.take("client", 1, window).is_ok());
        let wait = buckets.take("client", 1, window).unwrap_err();
        assert!(
            wait <= window,
            "waiting a whole window is always enough: {wait:?}"
        );

        std::thread::sleep(wait + Duration::from_millis(5));
        assert!(buckets.take("client", 1, window).is_ok());
    }

    #[test]
    fn raising_the_limit_keeps_the_buckets_but_changing_the_key_does_not() {
        let of = |key: &str, window: &str, max: i64| {
            let raw = node(max, window).with_prop("key", Value::string(key, origin()));
            decode(raw).0.unwrap().state().unwrap().compatibility
        };
        assert_eq!(
            of("ip", "1m", 10),
            of("ip", "1m", 1000),
            "a bigger allowance is still the same client"
        );
        assert_ne!(of("ip", "1m", 10), of("header:x-key", "1m", 10));
        assert_ne!(
            of("ip", "1m", 10),
            of("ip", "10m", 10),
            "a different window is a different count"
        );
    }

    #[test]
    fn it_guards_rather_than_observes() {
        assert_eq!(
            RateLimit.meta().role,
            gatel_plugin_runtime::Role::Middleware(Phase::Guard)
        );
        assert_eq!(
            RateLimit.meta().failure_policy,
            gatel_plugin_runtime::FailurePolicy::Closed
        );
    }

    #[test]
    fn building_without_state_fails_rather_than_limiting_nothing() {
        let (config, _) = decode(node(10, "1m"));
        let error = match config.unwrap().build(empty_context()) {
            Ok(_) => panic!("a rate limiter with no buckets would let everything through"),
            Err(error) => error,
        };
        assert!(error.contains("buckets"), "{error}");
    }
}
