//! Background services.
//!
//! Probes are tasks, and tasks outlive the generation that asked for them: a
//! reload that does not change an upstream's health configuration must not
//! restart its probing, or a gateway reloaded every minute would never
//! accumulate enough consecutive results to change a verdict.
//!
//! Nothing starts here until a generation is committed. A candidate that fails
//! to prepare, or loses a race, leaves no worker behind because it never
//! created one.

use std::collections::BTreeMap;
use std::sync::Arc;

use gatel_model::{Fingerprint, Hasher, ResourceId};
use gatel_observe::Telemetry;
use tokio::sync::watch;

use crate::census::{self, Census};
use crate::endpoint::{EndpointSet, probe_delay};
use crate::probe::probe_with_tls;
use crate::resolve;
use crate::upstream::{UpstreamRuntime, UpstreamRuntimes};

struct Worker {
    /// What the worker was started for. When this changes, it is replaced.
    identity: Fingerprint,
    stop: watch::Sender<bool>,
    handle: tokio::task::JoinHandle<()>,
}

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.stop.send(true);
        self.handle.abort();
    }
}

/// Owns every background task, and keeps them in step with the current plan.
pub struct Supervisor {
    /// Serializes complete reconciliations and terminal shutdown, not traffic.
    closed: tokio::sync::Mutex<bool>,
    workers: tokio::sync::Mutex<BTreeMap<ResourceId, Worker>>,
    /// Kept apart from the probe workers because the two are wanted
    /// independently: an upstream may be probed and not resolved, resolved and
    /// not probed, or both - and a reload that changes one must not restart
    /// the other.
    resolvers: tokio::sync::Mutex<BTreeMap<ResourceId, Worker>>,
    /// Sampling what probing does not report. One task for the whole process.
    census: Census,
    telemetry: Arc<Telemetry>,
}

impl std::fmt::Debug for Supervisor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Supervisor").finish_non_exhaustive()
    }
}

impl Supervisor {
    pub fn new(telemetry: Arc<Telemetry>) -> Self {
        Self {
            closed: tokio::sync::Mutex::new(false),
            workers: tokio::sync::Mutex::new(BTreeMap::new()),
            resolvers: tokio::sync::Mutex::new(BTreeMap::new()),
            census: Census::new(),
            telemetry,
        }
    }

    /// Start, keep or stop probes so they match the committed generation.
    ///
    /// Called after a commit, never before.
    pub async fn reconcile(&self, runtimes: &Arc<UpstreamRuntimes>) {
        let closed = self.closed.lock().await;
        if *closed {
            return;
        }
        self.census.follow(runtimes, &self.telemetry).await;
        let mut resolvers = self.resolvers.lock().await;
        let mut workers = self.workers.lock().await;
        let mut retiring = Vec::new();
        let resolve = reconcile_set(
            &mut resolvers,
            runtimes.iter().filter(|runtime| runtime.spec.has_names()),
            resolve::worker_identity,
            |id| tracing::debug!(target: "gatel::runtime", event = "resolver_stopped", upstream = id.name()),
            &mut retiring,
        );
        let probe = reconcile_set(
            &mut workers,
            runtimes.iter().filter(|runtime| runtime.spec.health.is_some()),
            worker_identity,
            |id| tracing::debug!(target: "gatel::runtime", event = "probe_stopped", upstream = id.name()),
            &mut retiring,
        );

        // Finish the old generation before starting any replacements.
        stop_batch(retiring).await;
        for (id, (identity, runtime)) in resolve {
            let (sender, receiver) = watch::channel(false);
            let handle = tokio::spawn(crate::worker::supervise(
                gatel_observe::workers::WorkerKind::Resolver,
                id.name().to_string(),
                Arc::clone(&self.telemetry),
                receiver,
                move |receiver| resolve::resolve_loop(Arc::clone(&runtime), receiver),
            ));
            resolvers.insert(
                id.clone(),
                Worker {
                    identity,
                    stop: sender,
                    handle,
                },
            );
            tracing::debug!(target: "gatel::runtime", event = "resolver_started", upstream = id.name());
        }
        for (id, (identity, runtime)) in probe {
            let (sender, receiver) = watch::channel(false);
            let telemetry = Arc::clone(&self.telemetry);
            let handle = tokio::spawn(crate::worker::supervise(
                gatel_observe::workers::WorkerKind::Probe,
                id.name().to_string(),
                Arc::clone(&telemetry),
                receiver,
                move |receiver| probe_loop(Arc::clone(&runtime), Arc::clone(&telemetry), receiver),
            ));
            workers.insert(
                id.clone(),
                Worker {
                    identity,
                    stop: sender,
                    handle,
                },
            );
            tracing::debug!(target: "gatel::runtime", event = "probe_started", upstream = id.name());
        }
    }

    /// Stop every worker and wait for it, so a process exit leaves nothing
    /// half-done.
    pub async fn shutdown(&self) {
        let mut closed = self.closed.lock().await;
        *closed = true;
        self.census.shutdown().await;
        let mut retiring = Vec::new();
        for map in [&self.resolvers, &self.workers] {
            let mut workers = map.lock().await;
            retiring.extend(std::mem::take(&mut *workers).into_values());
        }
        stop_batch(retiring).await;
    }

    pub async fn running(&self) -> Vec<ResourceId> {
        self.workers
            .lock()
            .await
            .iter()
            .filter(|(_, worker)| !worker.handle.is_finished())
            .map(|(id, _)| id.clone())
            .collect()
    }

    pub async fn resolving(&self) -> Vec<ResourceId> {
        self.resolvers
            .lock()
            .await
            .iter()
            .filter(|(_, worker)| !worker.handle.is_finished())
            .map(|(id, _)| id.clone())
            .collect()
    }
}

/// Diff the two indexed sets once. Unchanged live workers keep their counters
/// and lookup state. Finished workers need a replacement even on a no-op reload.
fn reconcile_set<'a>(
    current: &mut BTreeMap<ResourceId, Worker>,
    wanted: impl Iterator<Item = &'a Arc<UpstreamRuntime>>,
    identity: fn(&UpstreamRuntime) -> Fingerprint,
    on_retire: fn(&ResourceId),
    retiring: &mut Vec<Worker>,
) -> BTreeMap<&'a ResourceId, (Fingerprint, Arc<UpstreamRuntime>)> {
    let mut start: BTreeMap<_, _> = wanted
        .map(|runtime| (&runtime.spec.id, (identity(runtime), Arc::clone(runtime))))
        .collect();
    let retired: Vec<_> = current
        .iter()
        .filter_map(|(id, worker)| {
            if start
                .get(id)
                .is_some_and(|(expected, _)| *expected == worker.identity)
                && !worker.handle.is_finished()
            {
                start.remove(id);
                None
            } else {
                Some(id.clone())
            }
        })
        .collect();
    for id in retired {
        if let Some(worker) = current.remove(&id) {
            on_retire(&id);
            retiring.push(worker);
        }
    }
    start
}

async fn stop_batch(mut workers: Vec<Worker>) {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    for worker in &workers {
        let _ = worker.stop.send(true);
    }
    // All tasks run independently. Once the shared grace period runs out,
    // abort every straggler before waiting for any one of them to finish.
    for index in 0..workers.len() {
        if tokio::time::timeout_at(deadline, &mut workers[index].handle)
            .await
            .is_err()
        {
            for worker in &workers[index..] {
                worker.handle.abort();
            }
            for worker in &mut workers[index..] {
                let _ = (&mut worker.handle).await;
            }
            break;
        }
    }
}

/// What makes a probe worker the same worker across a reload: the check itself
/// and the set of endpoints it covers. Anything else may change freely.
fn worker_identity(runtime: &UpstreamRuntime) -> Fingerprint {
    let mut hasher = Hasher::new();
    match &runtime.spec.health {
        Some(health) => health.hash_into(&mut hasher),
        None => {
            hasher.update_none();
        }
    }
    hasher.update_u64(runtime.spec.protocol as u64);
    if let Some(tls) = runtime.pool.tls() {
        hasher.update_fingerprint(&tls.identity());
    }
    match &runtime.spec.tls {
        Some(tls) => tls.hash_into(&mut hasher),
        None => {
            hasher.update_none();
        }
    }
    hasher.update_unordered(&runtime.spec.endpoints, |endpoint, hasher| {
        hasher.update_str(&endpoint.id);
        endpoint.target.hash_into(hasher);
    });
    hasher.finish()
}

async fn probe_loop(
    runtime: Arc<UpstreamRuntime>,
    telemetry: Arc<Telemetry>,
    mut stop: watch::Receiver<bool>,
) {
    let Some(policy) = runtime.spec.health.clone() else {
        return;
    };
    let upstream = runtime.spec.id.name().to_string();
    let protocol = runtime.spec.protocol;
    let mut round: u64 = 0;

    loop {
        // Probe every endpoint at once: a hundred backends should take one
        // round trip, not a hundred. Read from the endpoint set rather than
        // the plan, because a name's addresses live there and change without
        // the plan changing.
        let mut checks = Vec::new();
        for endpoint in runtime.endpoints.all() {
            if endpoint.health() == crate::endpoint::Health::Draining {
                continue;
            }
            let kind = policy.kind.clone();
            let addresses = endpoint.addresses();
            let unix = endpoint.target.unix_path().map(std::path::Path::to_path_buf);
            let id = endpoint.id.clone();
            let timeout = policy.timeout;
            let tls = runtime.pool.tls();
            checks.push(async move {
                let result = match unix {
                    // A socket path has no addresses, so the address loop would
                    // have called it unhealthy for ever.
                    Some(path) => {
                        crate::probe::probe_unix_with_tls(&path, &kind, protocol, timeout, tls).await
                    }
                    None => probe_any(&addresses, &kind, protocol, timeout, tls).await,
                };
                (id, result)
            });
        }

        let results = tokio::select! {
            biased;
            _ = stop.changed() => return,
            results = join_all(checks) => results,
        };
        for (id, result) in &results {
            report(&runtime.endpoints, &upstream, id, result);
        }
        // Immediately, not on the census tick: a backend going down is exactly
        // the moment readiness should change.
        census::publish_one(&runtime, &telemetry);

        // Spread the next round so a large set does not probe in lockstep.
        let delay = probe_delay(&policy, round as usize, round);
        round = round.wrapping_add(1);
        tokio::select! {
            _ = stop.changed() => return,
            _ = tokio::time::sleep(delay) => {}
        }
    }
}

/// Probe every address a target currently has, and count the endpoint as
/// answering if any of them did.
///
/// The endpoint the balancer picks is the *name*, and dialling it tries each
/// address in turn — so "one address is dead" is already handled, and reporting
/// the name as unhealthy for it would take a working backend out of rotation.
async fn probe_any(
    addresses: &[std::net::SocketAddr],
    kind: &gatel_plan::HealthKind,
    protocol: gatel_plan::UpstreamProtocol,
    timeout: std::time::Duration,
    tls: Option<&gatel_tls::ClientTls>,
) -> Result<(), String> {
    if addresses.is_empty() {
        return Err("the name has not resolved to an address".to_string());
    }
    let started = tokio::time::Instant::now();
    let mut failures = Vec::new();
    for address in addresses {
        let remaining = timeout.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            return Err(format!("endpoint probe budget exhausted after {timeout:?}"));
        }
        match probe_with_tls(*address, kind, protocol, remaining, tls).await {
            Ok(()) => return Ok(()),
            Err(error) => failures.push(format!("{address}: {error}")),
        }
    }
    Err(failures.join("; "))
}

fn report(endpoints: &EndpointSet, upstream: &str, id: &str, result: &Result<(), String>) {
    if let Some(changed) = endpoints.report_probe(id, result.is_ok()) {
        // Only a change is worth an event: probing every second must not
        // produce a log line every second.
        tracing::info!(
            target: "gatel::runtime",
            event = "endpoint_health_changed",
            upstream,
            endpoint = id,
            health = changed.as_str(),
            detail = result.as_ref().err().map(String::as_str).unwrap_or(""),
        );
    }
}

/// Await a set of futures concurrently and collect the results.
///
/// Written out rather than pulled in from `futures` so this crate keeps its
/// short dependency list; the set is small and known.
pub(crate) async fn join_all<F, T>(futures: Vec<F>) -> Vec<T>
where
    F: std::future::Future<Output = T> + Send,
    T: Send,
{
    // Poll as children of this future, not detached spawned tasks. Cancelling
    // a probe/resolve round synchronously drops every unfinished operation.
    let mut pending: Vec<_> = futures.into_iter().map(|future| Some(Box::pin(future))).collect();
    let mut results: Vec<Option<T>> = std::iter::repeat_with(|| None).take(pending.len()).collect();
    let mut remaining = pending.len();
    std::future::poll_fn(move |cx| {
        for (index, slot) in pending.iter_mut().enumerate() {
            if let Some(future) = slot
                && let std::task::Poll::Ready(value) = future.as_mut().poll(cx)
            {
                results[index] = Some(value);
                *slot = None;
                remaining -= 1;
            }
        }
        if remaining == 0 {
            std::task::Poll::Ready(
                results
                    .iter_mut()
                    .map(|value| value.take().expect("completed child"))
                    .collect(),
            )
        } else {
            std::task::Poll::Pending
        }
    })
    .await
}

#[cfg(test)]
#[path = "supervisor_cancellation_tests.rs"]
mod cancellation_tests;

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use gatel_model::{Hasher as ModelHasher, Snapshot, SourceId, SourceRev, SourceSnapshot};
    use gatel_plan::{DirectiveMeta, Plan, Registry, compile, normalize};
    use gatel_plugin_runtime::{Bundle, Directive, DirectiveConfig};
    use salvo_core::Handler;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;
    use crate::endpoint::Health;
    use crate::registry::StateRegistry;

    struct Respond(DirectiveMeta);
    struct RespondConfig;

    impl DirectiveConfig for RespondConfig {
        fn hash_into(&self, hasher: &mut ModelHasher) {
            hasher.update_str("respond");
        }

        fn build(&self, _cx: gatel_plugin_runtime::BuildContext<'_>) -> Result<Arc<dyn Handler>, String> {
            Err("not built in tests".into())
        }

        fn describe(&self) -> String {
            "respond".into()
        }
    }

    impl Directive for Respond {
        fn meta(&self) -> &DirectiveMeta {
            &self.0
        }

        fn decode(
            &self,
            _: &gatel_model::Node,
            _: &mut gatel_model::Diagnostics,
        ) -> Option<Arc<dyn DirectiveConfig>> {
            Some(Arc::new(RespondConfig))
        }
    }

    pub(super) fn plan(text: &str) -> Plan {
        let registry = Registry::builder()
            .bundle(Bundle::new("std", "1").with(Respond(DirectiveMeta::terminal("respond"))))
            .build()
            .unwrap();
        let nodes = gatel_kdl::lower(text, "gatel.kdl").expect("valid KDL");
        let mut hasher = ModelHasher::new();
        hasher.update_str(text);
        let snapshot = Snapshot::new().with(SourceSnapshot::new(
            SourceId::file("main"),
            SourceRev(1),
            hasher.finish(),
            nodes,
        ));
        let spec = normalize(&snapshot, &registry).unwrap_or_else(|d| panic!("{d}"));
        compile(Arc::new(spec), &registry)
    }

    async fn backend(status: u16) -> SocketAddrHolder {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                tokio::spawn(async move {
                    let mut buffer = [0u8; 4096];
                    while let Ok(read) = stream.read(&mut buffer).await {
                        if read == 0 {
                            return;
                        }
                        let response = format!("HTTP/1.1 {status} X\r\nContent-Length: 0\r\n\r\n");
                        if stream.write_all(response.as_bytes()).await.is_err() {
                            return;
                        }
                    }
                });
            }
        });
        SocketAddrHolder { address, handle }
    }

    struct SocketAddrHolder {
        address: std::net::SocketAddr,
        handle: tokio::task::JoinHandle<()>,
    }

    impl Drop for SocketAddrHolder {
        fn drop(&mut self) {
            self.handle.abort();
        }
    }

    pub(super) fn config(address: std::net::SocketAddr, check: &str) -> String {
        format!(
            r#"
global {{ http "127.0.0.1:1" }}
upstream "api" {{
    endpoint "{address}"
    health {check}
}}
site "*" {{ route "/" {{ proxy upstream="api" }} }}
"#
        )
    }

    /// Wait for a condition, so a test does not depend on how fast a probe runs.
    async fn eventually(mut condition: impl FnMut() -> bool) -> bool {
        for _ in 0..100 {
            if condition() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        false
    }

    #[tokio::test(start_paused = true)]
    async fn stuck_workers_share_one_shutdown_deadline() {
        let mut workers = Vec::new();
        for _ in 0..8 {
            let (stop, mut receiver) = watch::channel(false);
            let handle = tokio::spawn(async move {
                receiver.changed().await.unwrap();
                std::future::pending::<()>().await;
            });
            workers.push(Worker {
                identity: Hasher::new().finish(),
                stop,
                handle,
            });
        }
        let start = tokio::time::Instant::now();
        stop_batch(workers).await;
        assert_eq!(start.elapsed(), std::time::Duration::from_secs(5));
    }

    #[tokio::test]
    async fn a_probe_moves_an_endpoint_from_unknown_to_healthy() {
        let backend = backend(200).await;
        let state = StateRegistry::new();
        let plan = plan(&config(
            backend.address,
            r#""http" path="/healthz" interval="50ms" timeout="40ms" healthy-threshold=1"#,
        ));
        let (runtimes, _) = UpstreamRuntimes::resolve(&plan, &state, std::path::Path::new(".")).unwrap();

        let endpoints = Arc::clone(&runtimes.iter().next().unwrap().endpoints);
        assert_eq!(endpoints.all()[0].health(), Health::Unknown);

        let supervisor = Supervisor::new(Telemetry::new());
        supervisor.reconcile(&Arc::new(runtimes)).await;
        assert!(
            eventually(|| endpoints.all()[0].health() == Health::Healthy).await,
            "the probe should have reported success"
        );
        supervisor.shutdown().await;
    }

    #[tokio::test]
    async fn a_failing_backend_is_taken_out_of_rotation() {
        let backend = backend(503).await;
        let state = StateRegistry::new();
        let plan = plan(&config(
            backend.address,
            r#""http" path="/healthz" interval="50ms" timeout="40ms" unhealthy-threshold=2"#,
        ));
        let (runtimes, _) = UpstreamRuntimes::resolve(&plan, &state, std::path::Path::new(".")).unwrap();
        let endpoints = Arc::clone(&runtimes.iter().next().unwrap().endpoints);

        let supervisor = Supervisor::new(Telemetry::new());
        supervisor.reconcile(&Arc::new(runtimes)).await;
        assert!(
            eventually(|| endpoints.eligible().is_empty()).await,
            "a 503 backend is not eligible"
        );
        supervisor.shutdown().await;
    }

    #[tokio::test]
    async fn an_unrelated_reload_does_not_restart_probing() {
        let backend = backend(200).await;
        let state = StateRegistry::new();
        let check = r#""tcp" interval="50ms" timeout="40ms" healthy-threshold=2"#;
        let (runtimes, _) = UpstreamRuntimes::resolve(
            &plan(&config(backend.address, check)),
            &state,
            std::path::Path::new("."),
        )
        .unwrap();
        let runtimes = Arc::new(runtimes);

        let supervisor = Supervisor::new(Telemetry::new());
        supervisor.reconcile(&runtimes).await;
        let endpoints = Arc::clone(&runtimes.iter().next().unwrap().endpoints);
        assert!(eventually(|| endpoints.all()[0].health() == Health::Healthy).await);

        // Same upstream, same check: reconciling again must leave the worker
        // alone rather than restart its counters.
        let (again, _) = UpstreamRuntimes::resolve(
            &plan(&config(backend.address, check)),
            &state,
            std::path::Path::new("."),
        )
        .unwrap();
        supervisor.reconcile(&Arc::new(again)).await;
        assert_eq!(
            endpoints.all()[0].health(),
            Health::Healthy,
            "the verdict must survive a reload"
        );
        assert_eq!(supervisor.running().await.len(), 1);
        supervisor.shutdown().await;
    }

    #[tokio::test]
    async fn finished_workers_restart_on_an_unchanged_reload() {
        let backend = backend(200).await;
        let (runtimes, _) = UpstreamRuntimes::resolve(
            &plan(&config(
                backend.address,
                r#""tcp" interval="50ms" timeout="40ms""#,
            )),
            &StateRegistry::new(),
            std::path::Path::new("."),
        )
        .unwrap();
        let runtimes = Arc::new(runtimes);
        let supervisor = Supervisor::new(Telemetry::new());
        supervisor.reconcile(&runtimes).await;
        let aborted = supervisor
            .workers
            .lock()
            .await
            .values()
            .next()
            .unwrap()
            .handle
            .abort_handle();
        aborted.abort();
        assert!(eventually(|| aborted.is_finished()).await);
        assert!(supervisor.running().await.is_empty());
        supervisor.reconcile(&runtimes).await;
        assert_eq!(supervisor.running().await.len(), 1);
        supervisor.shutdown().await;
    }

    #[tokio::test]
    async fn removing_the_health_check_stops_the_worker() {
        let backend = backend(200).await;
        let state = StateRegistry::new();
        let (with, _) = UpstreamRuntimes::resolve(
            &plan(&config(
                backend.address,
                r#""tcp" interval="50ms" timeout="40ms""#,
            )),
            &state,
            std::path::Path::new("."),
        )
        .unwrap();

        let supervisor = Supervisor::new(Telemetry::new());
        supervisor.reconcile(&Arc::new(with)).await;
        assert_eq!(supervisor.running().await.len(), 1);

        let without = format!(
            r#"
global {{ http "127.0.0.1:1" }}
upstream "api" {{ endpoint "{}" }}
site "*" {{ route "/" {{ proxy upstream="api" }} }}
"#,
            backend.address
        );
        let (plain, _) =
            UpstreamRuntimes::resolve(&plan(&without), &state, std::path::Path::new(".")).unwrap();
        supervisor.reconcile(&Arc::new(plain)).await;
        assert!(supervisor.running().await.is_empty(), "no check means no worker");
        supervisor.shutdown().await;
    }

    #[tokio::test]
    async fn an_upstream_without_a_check_never_starts_a_worker() {
        let state = StateRegistry::new();
        let plan = plan(
            r#"
global { http "127.0.0.1:1" }
upstream "api" { endpoint "127.0.0.1:9" }
site "*" { route "/" { proxy upstream="api" } }
"#,
        );
        let (runtimes, _) = UpstreamRuntimes::resolve(&plan, &state, std::path::Path::new(".")).unwrap();
        let supervisor = Supervisor::new(Telemetry::new());
        supervisor.reconcile(&Arc::new(runtimes)).await;
        assert!(supervisor.running().await.is_empty());
    }

    #[tokio::test]
    async fn drained_endpoint_survives_in_flight_and_subsequent_probes_until_undrained() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (probe_arrived_tx, probe_arrived_rx) = tokio::sync::oneshot::channel();
        let (release_probe_tx, release_probe_rx) = tokio::sync::oneshot::channel();
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits_clone = Arc::clone(&hits);
        let server = tokio::spawn(async move {
            let mut arrived = Some(probe_arrived_tx);
            let mut release = Some(release_probe_rx);
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let count = hits_clone.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let arrived = if count == 0 { arrived.take() } else { None };
                let release = if count == 0 { release.take() } else { None };
                tokio::spawn(async move {
                    let mut buffer = [0u8; 1024];
                    let Ok(read) = stream.read(&mut buffer).await else {
                        return;
                    };
                    if read == 0 {
                        return;
                    }
                    if let Some(tx) = arrived {
                        let _ = tx.send(());
                    }
                    if let Some(rx) = release {
                        let _ = rx.await;
                    }
                    let _ = stream
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                        .await;
                });
            }
        });

        let state = StateRegistry::new();
        let plan = plan(&config(
            address,
            r#""http" path="/healthz" interval="50ms" timeout="45ms" healthy-threshold=1"#,
        ));
        let (runtimes, _) = UpstreamRuntimes::resolve(&plan, &state, std::path::Path::new(".")).unwrap();
        let runtimes = Arc::new(runtimes);
        let endpoints = Arc::clone(&runtimes.iter().next().unwrap().endpoints);
        let endpoint_id = address.to_string();

        let supervisor = Supervisor::new(Telemetry::new());
        supervisor.reconcile(&runtimes).await;

        // Wait until the first probe connection is actively in flight, then drain
        // before the backend replies 200 OK.
        probe_arrived_rx.await.unwrap();
        assert!(endpoints.drain(&endpoint_id));
        assert_eq!(endpoints.all()[0].health(), Health::Draining);
        let _ = release_probe_tx.send(());

        // Across multiple probe intervals, neither the completing in-flight probe
        // nor subsequent rounds may overwrite Draining or dial the drained backend.
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert_eq!(endpoints.all()[0].health(), Health::Draining);
        assert!(endpoints.eligible().is_empty());
        assert_eq!(
            hits.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "draining endpoints should not be probed while drained"
        );

        assert!(endpoints.undrain(&endpoint_id));
        assert!(
            eventually(|| endpoints.all()[0].health() == Health::Healthy).await,
            "undraining should restore probe eligibility"
        );
        supervisor.shutdown().await;
        server.abort();
    }
}
