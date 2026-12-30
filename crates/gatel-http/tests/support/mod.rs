//! Shared harness: a gateway wired exactly the way the binary wires one, plus
//! a raw HTTP client so the tests depend on the wire rather than on a client
//! library agreeing with us.

#![allow(dead_code)]

pub mod acme_ca;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use gatel_http::{BindTable, Resources, Runtime, Server, prepare};
use gatel_model::{Snapshot, SourceId, SourceSnapshot};
use gatel_plan::{GenerationStore, Outcome, Registry};
use gatel_state::StateRegistry;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

// ---------------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------------

pub struct Gateway {
    pub blocking_budget: Option<Arc<gatel_plugin_runtime::blocking::Budget>>,
    pub store: Arc<GenerationStore<Arc<Runtime>>>,
    pub binds: Arc<BindTable>,
    pub state: Arc<StateRegistry>,
    pub certificates: Arc<gatel_tls::CertificateStore>,
    pub challenges: Arc<gatel_tls::Challenges>,
    /// The account with the certificate authority, opened on first use and
    /// kept: it is the process's, not a generation's.
    pub acme: std::sync::Mutex<Option<Arc<gatel_tls::Acme>>>,
    pub telemetry: Arc<gatel_observe::Telemetry>,
    pub server: Arc<Server>,
    pub registry: Registry,
    pub directory: PathBuf,
    /// A reopened gateway shares the first one's directory and must not delete
    /// it out from under the test.
    owns_directory: bool,
    revision: std::cell::Cell<u64>,
}

impl Gateway {
    pub fn new(tag: &str) -> Self {
        // SystemTime can repeat across parallel tests (notably on Windows).
        // A process-local sequence keeps equal tags from sharing a directory.
        static NEXT_DIRECTORY: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let sequence = NEXT_DIRECTORY.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        // Darwin's temporary root is long and sockaddr_un is only 104 bytes.
        // Keep the fixture component compact for real Unix-socket backends.
        let directory = std::env::temp_dir().join(format!(
            "gt-{:x}-{sequence:x}-{:x}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        let builder = {
            use std::os::unix::fs::DirBuilderExt;
            let mut builder = builder;
            builder.mode(0o700);
            builder
        };
        builder
            .create(&directory)
            .unwrap_or_else(|error| panic!("fixture {tag}: {error}"));
        let store = Arc::new(GenerationStore::new());
        let binds = Arc::new(BindTable::new());
        Self {
            server: Arc::new(Server::new(Arc::clone(&store), Arc::clone(&binds))),
            blocking_budget: None,
            store,
            binds,
            state: Arc::new(StateRegistry::new()),
            certificates: Arc::new(gatel_tls::CertificateStore::new()),
            challenges: gatel_tls::Challenges::new(),
            acme: std::sync::Mutex::new(None),
            telemetry: gatel_observe::Telemetry::new(),
            registry: Registry::builder()
                .bundle(gatel_bundle_std::bundle())
                .build()
                .unwrap(),
            directory,
            revision: std::cell::Cell::new(0),
            owns_directory: true,
        }
    }

    /// Stop serving and release every socket, the way a process exiting does.
    ///
    /// Needed before [`Gateway::reopen`], because two of these in one test are
    /// two processes only in the ways that matter — the sockets are real and
    /// only one of them can have a port.
    pub async fn stop(&self) {
        let acme = self.acme.lock().unwrap_or_else(|p| p.into_inner()).clone();
        if let Some(acme) = acme {
            acme.shutdown().await;
        }
        self.server.shutdown().await;
        self.binds.retain(&[]);
    }

    /// A second process over the same configuration directory.
    ///
    /// Everything a process owns starts empty — the certificate store, the
    /// generation, the state — and everything on disk is still there, which is
    /// what a restart is.
    pub fn reopen(previous: &Gateway) -> Self {
        let store = Arc::new(GenerationStore::new());
        let binds = Arc::new(BindTable::new());
        Self {
            blocking_budget: None,
            server: Arc::new(Server::new(Arc::clone(&store), Arc::clone(&binds))),
            store,
            binds,
            state: Arc::new(StateRegistry::new()),
            certificates: Arc::new(gatel_tls::CertificateStore::new()),
            challenges: gatel_tls::Challenges::new(),
            acme: std::sync::Mutex::new(None),
            telemetry: gatel_observe::Telemetry::new(),
            registry: Registry::builder()
                .bundle(gatel_bundle_std::bundle())
                .build()
                .unwrap(),
            directory: previous.directory.clone(),
            revision: std::cell::Cell::new(0),
            owns_directory: false,
        }
    }

    /// Apply a configuration exactly the way the binary does.
    pub async fn apply(&self, kdl: &str) -> Outcome {
        self.apply_mode(kdl, false).await
    }

    pub async fn refresh(&self, kdl: &str) -> Outcome {
        self.apply_mode(kdl, true).await
    }

    async fn apply_mode(&self, kdl: &str, refresh: bool) -> Outcome {
        let path = self.directory.join("gatel.kdl");
        std::fs::write(&path, kdl).unwrap();
        self.revision.set(self.revision.get() + 1);

        let source = gatel_kdl::snapshot(
            &path,
            SourceId::file("main"),
            Some(&SourceSnapshot::new(
                SourceId::file("main"),
                gatel_model::SourceRev(self.revision.get() - 1),
                gatel_model::Hasher::new().finish(),
                Vec::new(),
            )),
        );
        let snapshot = match source {
            Ok(source) => Snapshot::new().with(source),
            Err(diagnostics) => {
                let outcome = Outcome::Rejected(diagnostics);
                outcome.record(&self.telemetry);
                return outcome;
            }
        };

        self.apply_snapshot_mode(&snapshot, refresh).await
    }

    /// Submit a complete multi-source observation through normal prepare/commit.
    /// Tests compose source revisions themselves; no runtime state is edited here.
    pub async fn apply_snapshot(&self, snapshot: &Snapshot) -> Outcome {
        self.apply_snapshot_mode(snapshot, false).await
    }

    async fn apply_snapshot_mode(&self, snapshot: &Snapshot, refresh: bool) -> Outcome {
        let binds = Arc::clone(&self.binds);
        let state = Arc::clone(&self.state);
        let certificates = Arc::clone(&self.certificates);
        let challenges = Arc::clone(&self.challenges);
        let acme = self.acme_factory();
        let telemetry = Arc::clone(&self.telemetry);
        let root = self.directory.clone();
        let ca_directory = self.directory.join("ca");
        let plugin_retirements = self.server.plugin_retirements().clone();
        let build = move |preparation: gatel_plan::Preparation<'_, Arc<Runtime>>| {
            prepare(
                &preparation,
                &Resources {
                    blocking_budget: self.blocking_budget.as_deref(),
                    blocking: self.server.blocking_executor(),
                    plugin_retirements: &plugin_retirements,
                    binds: &binds,
                    state: &state,
                    certificates: &certificates,
                    challenges: &challenges,
                    acme: &acme,
                    telemetry: &telemetry,
                    root: &root,
                    internal_ca: ca_directory.clone(),
                },
            )
        };
        let outcome = if refresh {
            self.store.refresh(snapshot, &self.registry, build)
        } else {
            self.store.attempt(snapshot, &self.registry, build)
        };
        outcome.record(&self.telemetry);
        if matches!(outcome, Outcome::Started { .. } | Outcome::Reloaded { .. }) {
            self.server.sync().await;
            // What `App::activate` does, so readiness in a test means what it
            // means in the binary: bound addresses, not intended ones.
            self.telemetry
                .health
                .committed(self.server.active_addresses().await.len());
        }
        outcome
    }

    /// Forget the metric series the current generation no longer names, the way
    /// `App::activate` does after a commit.
    pub fn retain_series(&self) {
        let Some(committed) = self.store.current() else {
            return;
        };
        let mut live = gatel_observe::Live::default();
        for listener in &committed.plan.listeners {
            live.listener(&listener.listener.name);
            for site in &listener.sites {
                for route in &site.routes {
                    live.route(site.id.name(), route.id.name());
                }
            }
        }
        for upstream in &committed.plan.spec.upstreams {
            live.upstream(upstream.id.name());
        }
        self.telemetry.metrics.retain(&live);
    }

    /// The account with the certificate authority, opened on first use, the way
    /// `App` does it.
    fn acme_factory(&self) -> impl Fn(&gatel_plan::Acme) -> Result<Arc<gatel_tls::Acme>, String> + use<'_> {
        move |config| {
            let mut held = self.acme.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(acme) = held.as_ref() {
                return Ok(Arc::clone(acme));
            }
            let acme = gatel_tls::Acme::new(
                config,
                &self.directory,
                Arc::clone(&self.challenges),
                Arc::clone(&self.certificates),
                Arc::clone(&self.telemetry),
            )?;
            *held = Some(Arc::clone(&acme));
            Ok(acme)
        }
    }

    /// What `App::activate` does for automatic certificates.
    pub async fn reconcile_acme(&self) {
        let Some(committed) = self.store.current() else {
            return;
        };
        if let Some((acme, wanted)) = &committed.runtime.acme {
            acme.reconcile(wanted.clone()).await;
        }
    }

    /// Keep an OS-assigned HTTP port bound until the gateway adopts it.
    /// Releasing a probe socket lets a parallel backend take the same port.
    pub fn reserve_http_port(&self) -> u16 {
        let socket = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        self.binds.adopt(socket).unwrap().port()
    }

    pub fn address(&self) -> SocketAddr {
        *self
            .store
            .current()
            .expect("a generation must be committed before asking where it serves")
            .runtime
            .listeners
            .keys()
            .next()
            .expect("every generation in these tests has one listener")
    }
}

impl Drop for Gateway {
    fn drop(&mut self) {
        if self.owns_directory {
            let _ = std::fs::remove_dir_all(&self.directory);
        }
    }
}

/// A port nothing is using, and that nothing else in this test run will take.
///
/// Asking the operating system for a free port hands the same one out again a
/// moment later, and each test binary is its own process with its own memory of
/// what it claimed — so two of them racing would collide, which is exactly the
/// intermittent failure that is worth not having. Each process therefore works
/// through a window of its own, derived from its id, and still checks that each
/// port is actually free before using it.
pub fn free_port() -> u16 {
    use std::sync::atomic::{AtomicU16, Ordering};

    const WINDOWS: u16 = 400;
    const PER_WINDOW: u16 = 100;
    const BASE: u16 = 20_000;

    static NEXT: AtomicU16 = AtomicU16::new(0);
    let window = (std::process::id() as u16) % WINDOWS;
    let start = BASE + window * PER_WINDOW;

    for _ in 0..PER_WINDOW {
        let offset = NEXT.fetch_add(1, Ordering::Relaxed) % PER_WINDOW;
        let port = start + offset;
        if std::net::TcpListener::bind(("127.0.0.1", port)).is_ok() {
            return port;
        }
    }
    // Every port in this window is busy, which means something else is using
    // them. Fall back to asking rather than failing the test.
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// A minimal HTTP/1.1 client: raw enough that the test depends on the wire,
/// not on a client library agreeing with us.
pub async fn request(address: SocketAddr, raw: &str) -> String {
    let mut stream = TcpStream::connect(address).await.expect("connect to the gateway");
    stream.write_all(raw.as_bytes()).await.unwrap();
    read_response(&mut stream).await
}

async fn read_response(stream: &mut TcpStream) -> String {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let read = match tokio::time::timeout(Duration::from_secs(5), stream.read(&mut chunk)).await {
            Ok(Ok(0)) | Err(_) => break,
            Ok(Ok(read)) => read,
            Ok(Err(_)) => break,
        };
        buffer.extend_from_slice(&chunk[..read]);
        let text = String::from_utf8_lossy(&buffer);
        // Stop once the declared body has arrived, so a keep-alive connection
        // does not make the read block until it times out.
        if let Some((head, body)) = text.split_once("\r\n\r\n")
            && let Some(length) = content_length(head)
            && body.len() >= length
        {
            break;
        }
    }
    String::from_utf8_lossy(&buffer).into_owned()
}

fn content_length(head: &str) -> Option<usize> {
    head.lines()
        .find(|line| line.to_ascii_lowercase().starts_with("content-length:"))
        .and_then(|line| line.split(':').nth(1))
        .and_then(|value| value.trim().parse().ok())
}

pub async fn get(address: SocketAddr, path: &str) -> String {
    request(
        address,
        &format!("GET {path} HTTP/1.1\r\nHost: example.com\r\nConnection: close\r\n\r\n"),
    )
    .await
}

/// A backend that reports which instance answered.
pub async fn backend(name: &'static str) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let mut buffer = [0u8; 8192];
                loop {
                    let Ok(read) = stream.read(&mut buffer).await else {
                        return;
                    };
                    if read == 0 {
                        return;
                    }
                    let head = String::from_utf8_lossy(&buffer[..read]).into_owned();
                    let forwarded = head
                        .lines()
                        .find(|line| line.to_ascii_lowercase().starts_with("x-forwarded-for:"))
                        .and_then(|line| line.split_once(':').map(|(_, value)| value))
                        .map(|value| value.trim().to_string())
                        .unwrap_or_else(|| "none".to_string());
                    let body = format!("{name} xff={forwarded}");
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: text/plain\r\n\r\n{body}",
                        body.len()
                    );
                    if stream.write_all(response.as_bytes()).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    address
}

/// Write a self-signed pair into the gateway's configuration directory and
/// return the KDL that points at it.
/// Write a private key the way anything that writes one should: readable by
/// nobody else. Loading refuses a key that is not.
pub fn write_key(path: &std::path::Path, pem: &str) {
    use std::io::Write;

    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path).unwrap().write_all(pem.as_bytes()).unwrap();
}

pub fn manual_certificate(gateway: &Gateway, host: &str) -> String {
    let generated = rcgen::generate_simple_self_signed(vec![host.to_string()]).unwrap();
    std::fs::write(gateway.directory.join("cert.pem"), generated.cert.pem()).unwrap();
    // A key must be readable by nobody else, or loading it is refused — which
    // is the point of the check, and is why the helper does it rather than
    // every caller remembering to.
    write_key(
        &gateway.directory.join("key.pem"),
        &generated.signing_key.serialize_pem(),
    );
    "tls cert=\"cert.pem\" key=\"key.pem\"".to_string()
}

/// A backend that accepts an upgrade and then echoes bytes back.
///
/// Deliberately not a WebSocket implementation: what the gateway must get right
/// is the handshake and the byte pipe, and a real framing library would only
/// hide whether it did.
pub async fn upgrade_backend() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let mut head = Vec::new();
                let mut byte = [0u8; 1];
                // Read exactly the request head, so whatever follows belongs to
                // the tunnel rather than being swallowed here.
                while stream.read_exact(&mut byte).await.is_ok() {
                    head.push(byte[0]);
                    if head.ends_with(b"\r\n\r\n") {
                        break;
                    }
                }
                let text = String::from_utf8_lossy(&head).to_ascii_lowercase();
                if !text.contains("upgrade: websocket") {
                    let _ = stream
                        .write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\n\r\n")
                        .await;
                    return;
                }
                if stream
                    .write_all(
                        b"HTTP/1.1 101 Switching Protocols\r\n\
                          Connection: Upgrade\r\nUpgrade: websocket\r\n\
                          Sec-WebSocket-Accept: test\r\n\r\n",
                    )
                    .await
                    .is_err()
                {
                    return;
                }
                let mut buffer = [0u8; 1024];
                while let Ok(read) = stream.read(&mut buffer).await {
                    if read == 0 {
                        return;
                    }
                    let echoed: Vec<u8> = b"echo:"
                        .iter()
                        .copied()
                        .chain(buffer[..read].iter().copied())
                        .collect();
                    if stream.write_all(&echoed).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    address
}
