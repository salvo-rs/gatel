//! Backend-independent invocation ownership. Preparing a backend must not start
//! request work; each returned future owns all work for exactly one invocation.
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use gatel_plugin_runtime::DirectiveMeta;
use tokio::io::AsyncRead;

use crate::pool::{IdlePool, REPLAYABLE_BODY_LIMIT, prefetch_small_input};
use crate::{ExchangeError, ExchangeRequest, Protocol, Running, Sink, Transport};

/// Validated HTTP input, without an assumed socket or child process.
pub struct Invocation {
    pub input: Box<dyn AsyncRead + Unpin + Send>,
    pub environment: gatel_cgi_protocol::environment::Environment,
    pub length: u64,
    pub head_request: bool,
    /// Absolute budget includes backend startup, exchange and output backpressure.
    pub deadline: tokio::time::Instant,
    pub idle_timeout: Duration,
    pub max_request: u64,
}

/// Configuration-only inputs. No request headers can choose the executable or
/// destination. Paths are relative to config_root unless already absolute.
#[derive(Clone, Copy)]
pub struct BackendConfig<'a> {
    /// Process backends must count cleanup as well as HTTP transfer admission.
    pub concurrency: usize,
    /// Optional per-invocation root + descendant limit. Network backends reject it.
    pub process_limit: Option<u32>,
    pub target: &'a str,
    pub config_root: &'a Path,
    pub root: &'a str,
    pub script: &'a str,
    pub remote_root: Option<&'a str>,
}

/// Plugin extension point for network, process, or in-process CGI backends.
/// This is a trusted Rust interface, not an OS sandbox or stable binary ABI.
pub trait BackendFactory: std::fmt::Debug + Send + Sync + 'static {
    fn meta(&self) -> &'static DirectiveMeta;
    /// Syntax validation only: no I/O and no request work.
    fn validate(&self, config: BackendConfig<'_>) -> Result<(), String>;
    /// Resolve immutable configuration. Do not spawn, connect, or detach tasks.
    fn prepare(&self, config: BackendConfig<'_>) -> Result<Arc<dyn Backend>, String>;
    /// Process admission persists across compatible prepared generations.
    /// Network adapters need no additional pool and retain the default path.
    fn prepare_with_capacity(
        &self,
        config: BackendConfig<'_>,
        _capacity: Arc<tokio::sync::Semaphore>,
    ) -> Result<Arc<dyn Backend>, String> {
        self.prepare(config)
    }
}

pub trait Backend: Send + Sync + 'static {
    /// Inert generation-local workers sharing this prepared backend's resources.
    /// Called once by the host's unified directive preparation, not per route.
    fn background(&self) -> Result<Vec<gatel_plugin_runtime::BackgroundTask>, String> {
        Ok(Vec::new())
    }
    /// Startup must be deferred into the returned future. The future owns all
    /// per-request resources; dropping it cancels the invocation. Process
    /// implementations must additionally arrange bounded kill/reap supervision.
    /// Finish the sink only after protocol completion (including child status).
    fn run(&self, invocation: Invocation, output: Sink) -> Running;
}

#[derive(Debug)]
pub(crate) struct NetworkFactory(pub Arc<dyn Protocol>);
impl BackendFactory for NetworkFactory {
    fn meta(&self) -> &'static DirectiveMeta {
        self.0.meta()
    }
    fn validate(&self, config: BackendConfig<'_>) -> Result<(), String> {
        if config.process_limit.is_some() {
            return Err("network CGI does not support process-limit".into());
        }
        target(config.target, config.config_root).map(|_| ())
    }
    fn prepare(&self, config: BackendConfig<'_>) -> Result<Arc<dyn Backend>, String> {
        self.validate(config)?;
        let pool = self
            .0
            .keep_alive()
            .then(|| Arc::new(IdlePool::new(config.concurrency)));
        Ok(Arc::new(NetworkBackend {
            target: target(config.target, config.config_root)?,
            protocol: self.0.clone(),
            pool,
            rotation: Arc::new(AtomicUsize::new(0)),
        }))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Target {
    Tcp(SocketAddr),
    Name {
        host: String,
        port: u16,
    },
    #[cfg(unix)]
    Unix(std::path::PathBuf),
}

fn target(value: &str, root: &Path) -> Result<Target, String> {
    if let Some(path) = value.strip_prefix("unix:") {
        if path.is_empty() {
            return Err("empty Unix socket path".into());
        }
        #[cfg(unix)]
        {
            return Ok(Target::Unix(root.join(path)));
        }
        #[cfg(not(unix))]
        {
            let _ = (path, root);
            return Err("Unix CGI sockets are unsupported on this platform".into());
        }
    }
    if let Ok(address) = value.parse::<SocketAddr>() {
        if address.port() == 0 {
            return Err("CGI backend must use a non-zero port".into());
        }
        return Ok(Target::Tcp(address));
    }
    if value.starts_with('[') {
        return Err("CGI backend IPv6 target must be `[address]:port`".into());
    }
    let Some((host, port_raw)) = value.rsplit_once(':') else {
        return Err("CGI backend must be `host:port`, `[ipv6]:port`, or `unix:path`".into());
    };
    let port: u16 = port_raw
        .parse()
        .map_err(|_| "CGI backend has an invalid port".to_string())?;
    if port == 0 {
        return Err("CGI backend must use a non-zero port".into());
    }
    check_host(host)?;
    Ok(Target::Name {
        host: host.to_ascii_lowercase(),
        port,
    })
}

fn check_host(host: &str) -> Result<(), String> {
    let trimmed = host.strip_suffix('.').unwrap_or(host);
    if trimmed.is_empty() || trimmed.len() > 253 {
        return Err("CGI backend host name is empty or too long".into());
    }
    for label in trimmed.split('.') {
        if label.is_empty()
            || label.len() > 63
            || label.starts_with('-')
            || label.ends_with('-')
            || !label.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return Err(format!("invalid CGI backend host `{host}`"));
        }
    }
    Ok(())
}

struct NetworkBackend {
    target: Target,
    protocol: Arc<dyn Protocol>,
    pool: Option<Arc<IdlePool>>,
    rotation: Arc<AtomicUsize>,
}

async fn dial_target(
    target: &Target,
    deadline: tokio::time::Instant,
    rotation: &AtomicUsize,
) -> Result<Box<dyn Transport>, ExchangeError> {
    let dial_deadline = deadline.min(tokio::time::Instant::now() + Duration::from_secs(5));
    match target {
        Target::Tcp(address) => {
            let stream = tokio::time::timeout_at(dial_deadline, tokio::net::TcpStream::connect(*address))
                .await
                .map_err(|_| ExchangeError::Timeout)?
                .map_err(|_| ExchangeError::Failed)?;
            let _ = stream.set_nodelay(true);
            Ok(Box::new(stream))
        }
        Target::Name { host, port } => {
            let resolved: Vec<SocketAddr> =
                tokio::time::timeout_at(dial_deadline, tokio::net::lookup_host((host.as_str(), *port)))
                    .await
                    .map_err(|_| ExchangeError::Timeout)?
                    .map_err(|_| ExchangeError::Failed)?
                    .collect();
            if resolved.is_empty() {
                return Err(ExchangeError::Failed);
            }
            let start = rotation.fetch_add(1, Ordering::Relaxed) % resolved.len();
            for offset in 0..resolved.len() {
                let now = tokio::time::Instant::now();
                if now >= dial_deadline {
                    return Err(ExchangeError::Timeout);
                }
                let remaining_addrs = (resolved.len() - offset) as u32;
                let slice = ((dial_deadline - now) / remaining_addrs).max(Duration::from_millis(250));
                let attempt_deadline = dial_deadline.min(now + slice);
                let addr = resolved[(start + offset) % resolved.len()];
                match tokio::time::timeout_at(attempt_deadline, tokio::net::TcpStream::connect(addr)).await {
                    Ok(Ok(stream)) => {
                        let _ = stream.set_nodelay(true);
                        return Ok(Box::new(stream));
                    }
                    Ok(Err(_)) => continue,
                    Err(_) if tokio::time::Instant::now() >= dial_deadline => {
                        return Err(ExchangeError::Timeout);
                    }
                    Err(_) => continue,
                }
            }
            Err(ExchangeError::Failed)
        }
        #[cfg(unix)]
        Target::Unix(path) => Ok(Box::new(
            tokio::time::timeout_at(dial_deadline, tokio::net::UnixStream::connect(path))
                .await
                .map_err(|_| ExchangeError::Timeout)?
                .map_err(|_| ExchangeError::Failed)?,
        )),
    }
}

impl Backend for NetworkBackend {
    fn run(&self, request: Invocation, output: Sink) -> Running {
        let target = self.target.clone();
        let protocol = self.protocol.clone();
        let pool = self.pool.clone();
        let rotation = self.rotation.clone();
        Box::pin(async move {
            let Some(pool) = pool else {
                let stream = dial_target(&target, request.deadline, &rotation).await?;
                return protocol
                    .run(
                        ExchangeRequest {
                            stream,
                            input: request.input,
                            environment: request.environment,
                            length: request.length,
                            head_request: request.head_request,
                            timeout: request
                                .deadline
                                .saturating_duration_since(tokio::time::Instant::now()),
                            idle_timeout: request.idle_timeout,
                            max_request: request.max_request,
                        },
                        output,
                    )
                    .await;
            };

            if let Some(reused) = pool.take(request.idle_timeout) {
                if request.length <= REPLAYABLE_BODY_LIMIT {
                    let body = prefetch_small_input(
                        request.input,
                        request.length,
                        request.deadline,
                        request.idle_timeout,
                    )
                    .await?;
                    return run_pooled_with_retry(
                        &target,
                        &protocol,
                        &pool,
                        &rotation,
                        reused,
                        body,
                        request.environment,
                        request.length,
                        request.head_request,
                        request.deadline,
                        request.idle_timeout,
                        request.max_request,
                        output,
                    )
                    .await;
                }
                let result = protocol
                    .run_reusable(
                        ExchangeRequest {
                            stream: reused,
                            input: request.input,
                            environment: request.environment,
                            length: request.length,
                            head_request: request.head_request,
                            timeout: request
                                .deadline
                                .saturating_duration_since(tokio::time::Instant::now()),
                            idle_timeout: request.idle_timeout,
                            max_request: request.max_request,
                        },
                        output,
                    )
                    .await?;
                if let Some(clean) = result {
                    pool.put(clean);
                }
                return Ok(());
            }

            let stream = dial_target(&target, request.deadline, &rotation).await?;
            let result = protocol
                .run_reusable(
                    ExchangeRequest {
                        stream,
                        input: request.input,
                        environment: request.environment,
                        length: request.length,
                        head_request: request.head_request,
                        timeout: request
                            .deadline
                            .saturating_duration_since(tokio::time::Instant::now()),
                        idle_timeout: request.idle_timeout,
                        max_request: request.max_request,
                    },
                    output,
                )
                .await?;
            if let Some(clean) = result {
                pool.put(clean);
            }
            Ok(())
        })
    }
}

fn is_idempotent_method(environment: &gatel_cgi_protocol::environment::Environment) -> bool {
    environment
        .iter()
        .find(|(name, _)| *name == "REQUEST_METHOD")
        .is_some_and(|(_, value)| {
            matches!(
                value,
                b"GET" | b"HEAD" | b"PUT" | b"DELETE" | b"OPTIONS" | b"TRACE"
            )
        })
}

#[allow(clippy::too_many_arguments)]
async fn run_pooled_with_retry(
    target: &Target,
    protocol: &Arc<dyn Protocol>,
    pool: &IdlePool,
    rotation: &AtomicUsize,
    reused: Box<dyn Transport>,
    body: bytes::Bytes,
    environment: gatel_cgi_protocol::environment::Environment,
    length: u64,
    head_request: bool,
    deadline: tokio::time::Instant,
    idle_timeout: Duration,
    max_request: u64,
    output: Sink,
) -> Result<(), ExchangeError> {
    let retry_output = output.clone_for_stale_retry();
    let idempotent = is_idempotent_method(&environment);
    match protocol
        .run_reusable(
            ExchangeRequest {
                stream: reused,
                input: Box::new(std::io::Cursor::new(body.clone())),
                environment: environment.clone(),
                length,
                head_request,
                timeout: deadline.saturating_duration_since(tokio::time::Instant::now()),
                idle_timeout,
                max_request,
            },
            output,
        )
        .await
    {
        Ok(maybe_clean) => {
            if let Some(clean) = maybe_clean {
                pool.put(clean);
            }
            Ok(())
        }
        Err(error)
            if retry_output.is_untouched()
                && (matches!(error, ExchangeError::Untransmitted)
                    || (idempotent && matches!(error, ExchangeError::StaleTransport))) =>
        {
            let fresh = dial_target(target, deadline, rotation).await?;
            let maybe_clean = protocol
                .run_reusable(
                    ExchangeRequest {
                        stream: fresh,
                        input: Box::new(std::io::Cursor::new(body)),
                        environment,
                        length,
                        head_request,
                        timeout: deadline.saturating_duration_since(tokio::time::Instant::now()),
                        idle_timeout,
                        max_request,
                    },
                    retry_output,
                )
                .await?;
            if let Some(clean) = maybe_clean {
                pool.put(clean);
            }
            Ok(())
        }
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_preserves_single_trailing_dot_and_rejects_multiple_trailing_dots() {
        let root = Path::new(".");
        assert_eq!(
            target("PHP-FPM.APP.SVC.CLUSTER.LOCAL.:9000", root).unwrap(),
            Target::Name {
                host: "php-fpm.app.svc.cluster.local.".to_string(),
                port: 9000,
            }
        );
        assert_eq!(
            target("localhost.:9000", root).unwrap(),
            Target::Name {
                host: "localhost.".to_string(),
                port: 9000,
            }
        );
        assert_eq!(
            target("php-fpm:9000", root).unwrap(),
            Target::Name {
                host: "php-fpm".to_string(),
                port: 9000,
            }
        );
        for invalid in [
            ".:9000",
            "..:9000",
            "php-fpm..:9000",
            "php-fpm.app.svc.cluster.local..:9000",
        ] {
            assert!(target(invalid, root).is_err(), "expected `{invalid}` to fail");
        }
    }

    #[test]
    fn rfc9110_idempotent_methods_are_exact_uppercase_matches() {
        for (method, expected) in [
            ("GET", true),
            ("HEAD", true),
            ("PUT", true),
            ("DELETE", true),
            ("OPTIONS", true),
            ("TRACE", true),
            ("POST", false),
            ("PATCH", false),
            ("CONNECT", false),
            ("get", false),
        ] {
            let mut env = gatel_cgi_protocol::environment::Environment::new(1024);
            env.insert("REQUEST_METHOD", method.as_bytes()).unwrap();
            assert_eq!(is_idempotent_method(&env), expected, "{method}");
        }
    }
}
