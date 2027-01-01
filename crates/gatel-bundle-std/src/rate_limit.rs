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
    fn extract(&self, request: &Request, client_ip: Option<IpAddr>, ipv6_prefix: u8) -> Option<String> {
        match self {
            Key::Ip => client_ip.map(|ip| ip_bucket_key(ip, ipv6_prefix)),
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

fn ip_bucket_key(ip: IpAddr, ipv6_prefix: u8) -> String {
    match ip.to_canonical() {
        IpAddr::V4(v4) => v4.to_string(),
        IpAddr::V6(v6) => {
            if v6.is_loopback() || v6.is_unspecified() || ipv6_prefix >= 128 {
                return v6.to_string();
            }
            let mask = u128::MAX << (128 - ipv6_prefix);
            let network = std::net::Ipv6Addr::from(u128::from(v6) & mask);
            format!("{network}/{ipv6_prefix}")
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
    /// Prefix length used to group IPv6 addresses into one client bucket.
    #[gatel(prop, default = 64)]
    ipv6_prefix: u16,
}

#[derive(Debug)]
pub struct Config {
    max: u32,
    window: Duration,
    key: Key,
    max_keys: u32,
    ipv6_prefix: u8,
}

impl DirectiveConfig for Config {
    fn hash_into(&self, hasher: &mut Hasher) {
        hasher.update_u64(self.max as u64);
        hasher.update_duration(self.window);
        hasher.update_str(&self.key.describe());
        hasher.update_u64(self.max_keys as u64);
        hasher.update_u64(self.ipv6_prefix as u64);
    }

    fn state_compatibility(&self) -> Option<gatel_model::Fingerprint> {
        // A table-capacity change explicitly resets this state. The ordinary
        // binding diff reports an incompatible restart; a failed candidate cannot change the
        // live table. Raising only the token allowance still preserves counts.
        let mut compatibility = Hasher::new();
        compatibility.update_str(&self.key.describe());
        compatibility.update_duration(self.window);
        compatibility.update_u64(self.max_keys as u64);
        compatibility.update_u64(self.ipv6_prefix as u64);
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
            ipv6_prefix: self.ipv6_prefix,
        }))
    }

    fn describe(&self) -> String {
        format!(
            "rate-limit {} per {:?} by {} (max-keys={}, ipv6-prefix={}, capacity changes reset counts)",
            self.max,
            self.window,
            self.key.describe(),
            self.max_keys,
            self.ipv6_prefix,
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
        if !(1..=128).contains(&fields.ipv6_prefix) {
            diagnostics.error(
                Code::InvalidValue,
                node.origin.clone(),
                "`ipv6-prefix` must be between 1 and 128",
            );
            return None;
        }
        let ipv6_prefix = fields.ipv6_prefix as u8;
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
            ipv6_prefix,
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
    /// One token costs window.as_nanos() credits, and each nanosecond adds
    /// max credits. Compatible generations always share the same window.
    credit: u128,
    last: Instant,
}

fn refill_delay(missing: u128, max: u32) -> Duration {
    let nanos = missing.div_ceil(u128::from(max));
    Duration::new((nanos / 1_000_000_000) as u64, (nanos % 1_000_000_000) as u32)
}

impl Bucket {
    /// The first instant at which forgetting this bucket cannot change its allowance.
    fn full_at(&self, capacity: u32, window: Duration) -> Option<Instant> {
        let full = window.as_nanos() * u128::from(capacity);
        self.last
            .checked_add(refill_delay(full.saturating_sub(self.credit), capacity))
    }
}

#[derive(Debug)]
struct PreviousPolicy {
    capacity: u32,
    window: Duration,
    deadlines: BTreeSet<(Instant, usize)>,
}

#[derive(Debug, Default)]
struct Table {
    clients: HashMap<Arc<str>, usize>,
    buckets: Vec<Bucket>,
    by_use: BTreeSet<(Instant, usize)>,
    by_refill: BTreeSet<(Instant, usize)>,
    refill_policy: Option<(u32, Duration)>,
    previous: Option<PreviousPolicy>,
}

impl Table {
    fn index(&mut self, slot: usize, capacity: u32, window: Duration) {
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
        let cost = window.as_nanos();
        let full = cost * u128::from(max);
        // Overlapping generations can use different allowances for the same table. Only
        // rebuild the refill ordering when an eviction actually needs the new policy.
        let policy = (max, window);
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
                    .filter_map(|(slot, bucket)| bucket.full_at(max, window).map(|at| (at, slot)))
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
                credit: full,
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
        // Duration::MAX in nanoseconds is below 2^94. Even two such
        // intervals multiplied by u32::MAX fit in u128.
        let elapsed = now.duration_since(bucket.last).as_nanos();
        bucket.credit = (bucket.credit + elapsed * u128::from(max)).min(full);
        bucket.last = now;

        let result = if bucket.credit >= cost {
            bucket.credit -= cost;
            Ok((bucket.credit / cost) as u32)
        } else {
            Err(refill_delay(cost - bucket.credit, max))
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
    ipv6_prefix: u8,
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
        let Some(key) = self.key.extract(request, client_ip, self.ipv6_prefix) else {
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
                crate::generated(depot);
                response.status_code(StatusCode::TOO_MANY_REQUESTS);
                add_retry_after(response, wait);
                add_header(response, "x-ratelimit-limit", &self.max.to_string());
                add_header(response, "x-ratelimit-remaining", "0");
                let _ = response.write_body("429 too many requests\n");
                ctrl.skip_rest();
            }
        }
    }
}

fn add_retry_after(response: &mut Response, wait: Duration) {
    let seconds = wait
        .as_secs()
        .saturating_add(u64::from(wait.subsec_nanos() != 0))
        .max(1);
    add_header(response, "retry-after", &seconds.to_string());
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
    fn ipv6_prefix_must_lie_between_1_and_128() {
        for bad in [0, 129, 256] {
            let (config, diagnostics) =
                decode(node(10, "1m").with_prop("ipv6-prefix", Value::int(bad, origin())));
            assert!(config.is_none(), "prefix {bad} should be rejected");
            assert!(
                diagnostics
                    .to_string()
                    .contains("`ipv6-prefix` must be between 1 and 128"),
                "{diagnostics}"
            );
        }
        for good in [1, 48, 64, 128] {
            let (config, diagnostics) =
                decode(node(10, "1m").with_prop("ipv6-prefix", Value::int(good, origin())));
            assert!(config.is_some(), "{diagnostics}");
            assert!(!diagnostics.has_errors(), "{diagnostics}");
        }
    }

    #[tokio::test]
    async fn ipv6_clients_share_a_default_64_subnet_bucket_and_canonicalize_mapped_ipv4() {
        struct OkTerminal;
        #[async_trait]
        impl Handler for OkTerminal {
            async fn handle(&self, _: &mut Request, _: &mut Depot, res: &mut Response, _: &mut FlowCtrl) {
                res.status_code(StatusCode::OK);
            }
        }

        let handler = RateLimitHandler {
            buckets: Arc::new(Buckets::new(32)),
            max: 1,
            window: Duration::from_secs(60),
            key: Key::Ip,
            ipv6_prefix: 64,
        };
        let send = |addr: &str| {
            let handler = &handler;
            let ip: IpAddr = addr.parse().unwrap();
            async move {
                let mut req = Request::default();
                let mut depot = Depot::new();
                gatel_plugin_runtime::RequestContext::new(Some(ip), false).install(&mut depot);
                let mut res = Response::new();
                let mut ctrl = FlowCtrl::new(vec![Arc::new(OkTerminal)]);
                handler.handle(&mut req, &mut depot, &mut res, &mut ctrl).await;
                res.status_code.unwrap_or(StatusCode::OK)
            }
        };

        // Rotating /128 addresses inside 2001:db8:1:2::/64 shares one quota bucket.
        assert_eq!(send("2001:db8:1:2::1").await, StatusCode::OK);
        assert_eq!(
            send("2001:db8:1:2::dead:beef").await,
            StatusCode::TOO_MANY_REQUESTS
        );

        // A different /64 subnet gets its own bucket.
        assert_eq!(send("2001:db8:1:3::1").await, StatusCode::OK);

        // Dual-stack IPv4-mapped IPv6 (`::ffff:192.0.2.1`) shares the canonical IPv4 bucket.
        assert_eq!(send("192.0.2.1").await, StatusCode::OK);
        assert_eq!(send("::ffff:192.0.2.1").await, StatusCode::TOO_MANY_REQUESTS);

        // Loopback (`::1`) is never collapsed with unspecified (`::`).
        assert_eq!(ip_bucket_key("::1".parse().unwrap(), 64), "::1");
        assert_eq!(ip_bucket_key("::".parse().unwrap(), 64), "::");

        // Custom `ipv6-prefix=128` counts each host address separately, while `/48` groups wider subnets.
        assert_ne!(
            ip_bucket_key("2001:db8:1:2::1".parse().unwrap(), 128),
            ip_bucket_key("2001:db8:1:2::dead:beef".parse().unwrap(), 128),
        );
        assert_eq!(
            ip_bucket_key("2001:db8:1:2::1".parse().unwrap(), 48),
            ip_bucket_key("2001:db8:1:99::1".parse().unwrap(), 48),
        );
    }

    #[test]
    fn changing_ipv6_prefix_updates_fingerprint_and_state_compatibility() {
        let cfg_64 = decode(node(10, "1m")).0.unwrap();
        let cfg_48 = decode(node(10, "1m").with_prop("ipv6-prefix", Value::int(48, origin())))
            .0
            .unwrap();
        let cfg_128 = decode(node(10, "1m").with_prop("ipv6-prefix", Value::int(128, origin())))
            .0
            .unwrap();
        let hash = |cfg: &Arc<dyn DirectiveConfig>| {
            let mut h = Hasher::new();
            cfg.hash_into(&mut h);
            h.finish()
        };
        assert_ne!(hash(&cfg_64), hash(&cfg_48));
        assert_ne!(hash(&cfg_64), hash(&cfg_128));
        assert_ne!(
            cfg_64.state().unwrap().compatibility,
            cfg_48.state().unwrap().compatibility
        );
        assert_ne!(
            cfg_64.state().unwrap().compatibility,
            cfg_128.state().unwrap().compatibility
        );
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
                assert_eq!(table.by_refill, expected(max));
                let other = table.previous.as_ref().unwrap();
                assert_eq!(other.deadlines, expected(other.capacity));
                assert_eq!(table.clients.len(), 16);
            }
        }
    }

    #[test]
    fn frequent_rejections_do_not_postpone_a_refill() {
        let buckets = Buckets::new(2);
        let mut table = Table::default();
        let start = Instant::now();
        let window = Duration::from_secs(86_400);
        for key in ["busy", "quiet"] {
            assert_eq!(buckets.take_at(&mut table, key, 1, window, start), Ok(0));
        }
        for n in 1..=1_000 {
            let elapsed = Duration::from_millis(n * 50);
            assert_eq!(
                buckets.take_at(&mut table, "busy", 1, window, start + elapsed),
                Err(window - elapsed)
            );
        }
        assert_eq!(
            buckets.take_at(&mut table, "quiet", 1, window, start + Duration::from_secs(50)),
            Err(Duration::from_secs(86_350))
        );
        for key in ["busy", "quiet"] {
            assert_eq!(buckets.take_at(&mut table, key, 1, window, start + window), Ok(0));
        }
    }

    #[test]
    fn refill_arithmetic_handles_long_windows_and_fractional_nanoseconds() {
        let buckets = Buckets::new(2);
        let mut table = Table::default();
        let start = Instant::now();
        let window = Duration::from_nanos(10);
        for _ in 0..3 {
            buckets.take_at(&mut table, "a", 3, window, start).unwrap();
        }
        assert_eq!(
            buckets.take_at(&mut table, "a", 3, window, start),
            Err(Duration::from_nanos(4))
        );
        assert_eq!(buckets.take_at(&mut table, "a", 3, window, start + window), Ok(2));
        let full = Duration::MAX.as_nanos() * u128::from(u32::MAX);
        assert_eq!(refill_delay(full, u32::MAX), Duration::MAX);
        assert_eq!(
            buckets.take_at(&mut table, "b", u32::MAX, Duration::MAX, start),
            Ok(u32::MAX - 1)
        );
    }

    #[test]
    fn retry_after_rounds_up_without_overflow() {
        let mut response = Response::new();
        for (ms, seconds) in [
            (0, 1),
            (100, 1),
            (1000, 1),
            (1001, 2),
            (1500, 2),
            (2000, 2),
            (2999, 3),
        ] {
            add_retry_after(&mut response, Duration::from_millis(ms));
            assert_eq!(response.headers()["retry-after"], seconds.to_string());
        }
        add_retry_after(&mut response, Duration::MAX);
        assert_eq!(response.headers()["retry-after"], u64::MAX.to_string());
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
