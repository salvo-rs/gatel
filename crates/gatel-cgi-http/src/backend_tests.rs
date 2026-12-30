use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;

#[derive(Debug, Clone, Copy)]
enum Mode {
    Complete,
    Pending,
    Panic,
    Fail,
    Unavailable,
    Timeout,
    Streaming,
}
#[derive(Debug)]
struct Factory;
impl BackendFactory for Factory {
    fn meta(&self) -> &'static DirectiveMeta {
        static META: DirectiveMeta = DirectiveMeta::terminal("local-cgi");
        &META
    }
    fn validate(&self, config: BackendConfig<'_>) -> Result<(), String> {
        if config.target == "local" {
            Ok(())
        } else {
            Err("expected local backend".into())
        }
    }
    fn prepare(&self, _: BackendConfig<'_>) -> Result<Arc<dyn Backend>, String> {
        panic!("decode must never prepare a backend")
    }
}

struct LocalBackend(Mode, Arc<AtomicUsize>);
impl Backend for LocalBackend {
    fn run(&self, invocation: Invocation, mut sink: Sink) -> Running {
        if matches!(self.0, Mode::Panic) {
            panic!("private backend failure");
        }
        let mode = self.0;
        let live = self.1.clone();
        Box::pin(async move {
            struct Active(Arc<AtomicUsize>);
            impl Drop for Active {
                fn drop(&mut self) {
                    self.0.fetch_sub(1, Ordering::SeqCst);
                }
            }
            live.fetch_add(1, Ordering::SeqCst);
            let _active = Active(live);
            let _input = invocation.input;
            if matches!(mode, Mode::Pending) {
                std::future::pending::<()>().await;
            }
            if matches!(mode, Mode::Fail) {
                return Err(ExchangeError::Failed);
            }
            if matches!(mode, Mode::Unavailable) {
                return Err(ExchangeError::Unavailable);
            }
            if matches!(mode, Mode::Timeout) {
                return Err(ExchangeError::Timeout);
            }
            if matches!(mode, Mode::Streaming) {
                sink.head(Head {
                    status: StatusCode::OK,
                    headers: http::HeaderMap::new(),
                    content_length: Some(2),
                })
                .await
                .map_err(|_| ExchangeError::Failed)?;
                sink.body(b"x").await.map_err(|_| ExchangeError::Failed)?;
                std::future::pending::<()>().await;
            }
            assert_eq!(invocation.length, 0);
            sink.head(Head {
                status: StatusCode::OK,
                headers: http::HeaderMap::new(),
                content_length: Some(0),
            })
            .await
            .map_err(|_| ExchangeError::Failed)?;
            sink.finish().await.map_err(|_| ExchangeError::Failed)
        })
    }
}

fn terminal(mode: Mode) -> (Terminal, Arc<AtomicUsize>) {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let live = Arc::new(AtomicUsize::new(0));
    (
        Terminal {
            config: Config {
                fields: Fields {
                    backend: "local".into(),
                    root: ".".into(),
                    script: "Cargo.toml".into(),
                    remote_root: None,
                    script_name: "/app".into(),
                    server_name: "localhost".into(),
                    concurrency: 1,
                    process_limit: None,
                    max_body: 1024,
                    buffer_unknown: true,
                    max_buffer: 1024,
                    timeout: 1,
                    idle_timeout: 1,
                    pass_authorization: false,
                },
                factory: Arc::new(Factory),
            },
            script: Script::resolve(root, ".", "Cargo.toml", "/app", None).unwrap(),
            backend: Arc::new(LocalBackend(mode, live.clone())),
            slots: Arc::new(Semaphore::new(1)),
        },
        live,
    )
}

#[test]
fn custom_backend_validation_does_not_impose_network_syntax_or_prepare() {
    let origin = gatel_model::Origin::synthetic("local");
    let directive = backend_directive(Factory);
    for (target, valid) in [("local", true), ("127.0.0.1:9000", false)] {
        let node = Node::new("local-cgi", origin.clone())
            .with_arg(gatel_model::Value::string(target, origin.clone()))
            .with_prop("root", gatel_model::Value::string("missing-root", origin.clone()))
            .with_prop("script", gatel_model::Value::string("app", origin.clone()));
        assert_eq!(directive.decode(&node, &mut Diagnostics::new()).is_some(), valid);
    }
}

#[test]
fn process_limit_changes_plan_identity_but_preserves_capacity() {
    let (terminal, _) = terminal(Mode::Complete);
    let mut config = terminal.config;
    let capacity = config.state().unwrap().compatibility;
    let mut identities = Vec::new();
    for limit in [None, Some(1), Some(64), Some(1024)] {
        config.fields.process_limit = limit;
        assert_eq!(
            config.backend_config(std::path::Path::new(".")).process_limit,
            limit
        );
        let mut hash = Hasher::new();
        config.hash_into(&mut hash);
        let identity = hash.finish();
        assert!(!identities.contains(&identity));
        identities.push(identity);
        assert_eq!(config.state().unwrap().compatibility, capacity);
    }
}

#[tokio::test]
async fn missing_request_context_is_not_plaintext() {
    let (terminal, live) = terminal(Mode::Complete);
    let result = terminal.execute(&mut Request::default(), &Depot::new()).await;
    assert!(matches!(result, Err(StatusCode::INTERNAL_SERVER_ERROR)));
    assert_eq!(live.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn closed_output_preserves_pre_header_backend_error_status() {
    for (mode, expected) in [
        (Mode::Unavailable, StatusCode::SERVICE_UNAVAILABLE),
        (Mode::Timeout, StatusCode::GATEWAY_TIMEOUT),
        (Mode::Fail, StatusCode::BAD_GATEWAY),
    ] {
        let (terminal, live) = terminal(mode);
        let error = terminal
            .execute(&mut Request::default(), &plaintext_depot())
            .await
            .err()
            .unwrap();
        assert_eq!(error, expected);
        assert_eq!(live.load(Ordering::SeqCst), 0);
        assert_eq!(terminal.slots.available_permits(), 1);
    }
}

#[tokio::test]
async fn non_network_backend_completion_failure_and_factory_panic_release_capacity() {
    for mode in [Mode::Complete, Mode::Fail, Mode::Panic] {
        let (terminal, live) = terminal(mode);
        let result = terminal
            .execute(&mut Request::default(), &plaintext_depot())
            .await;
        if matches!(mode, Mode::Complete) {
            assert_eq!(result.unwrap().0.status, StatusCode::OK);
        } else {
            assert!(matches!(result, Err(StatusCode::BAD_GATEWAY)));
        }
        assert_eq!(terminal.slots.available_permits(), 1);
        assert_eq!(live.load(Ordering::SeqCst), 0);
    }
}

#[tokio::test(start_paused = true)]
async fn backend_startup_timeout_and_cancellation_drop_work_and_release_capacity() {
    use std::future::Future;
    let (terminal, live) = terminal(Mode::Pending);
    let mut request = Request::default();
    let depot = plaintext_depot();
    let mut pending = Box::pin(terminal.execute(&mut request, &depot));
    let mut context = Context::from_waker(std::task::Waker::noop());
    assert!(pending.as_mut().poll(&mut context).is_pending());
    assert_eq!(live.load(Ordering::SeqCst), 1);
    assert_eq!(terminal.slots.available_permits(), 0);
    assert!(matches!(
        terminal.execute(&mut Request::default(), &depot).await,
        Err(StatusCode::SERVICE_UNAVAILABLE)
    ));
    drop(pending);
    assert_eq!(live.load(Ordering::SeqCst), 0);
    assert_eq!(terminal.slots.available_permits(), 1);
    assert!(matches!(
        terminal.execute(&mut Request::default(), &depot).await,
        Err(StatusCode::GATEWAY_TIMEOUT)
    ));
    assert_eq!(live.load(Ordering::SeqCst), 0);
    assert_eq!(terminal.slots.available_permits(), 1);
}

#[tokio::test]
async fn response_stream_owns_non_network_work_after_headers() {
    use futures_util::StreamExt;
    let (terminal, live) = terminal(Mode::Streaming);
    let (head, mut stream) = terminal
        .execute(&mut Request::default(), &plaintext_depot())
        .await
        .unwrap();
    assert_eq!(head.status, StatusCode::OK);
    assert_eq!(stream.next().await.unwrap().unwrap(), Bytes::from_static(b"x"));
    assert_eq!(live.load(Ordering::SeqCst), 1);
    assert_eq!(terminal.slots.available_permits(), 0);
    drop(stream);
    assert_eq!(live.load(Ordering::SeqCst), 0);
    assert_eq!(terminal.slots.available_permits(), 1);
}

#[derive(Debug)]
struct PooledTestProtocol {
    calls: Arc<AtomicUsize>,
    stale_after_partial_read: bool,
}

impl Protocol for PooledTestProtocol {
    fn meta(&self) -> &'static DirectiveMeta {
        static META: DirectiveMeta = DirectiveMeta::terminal("pooled-test-cgi");
        &META
    }

    fn keep_alive(&self) -> bool {
        true
    }

    fn run(&self, _request: ExchangeRequest, _output: Sink) -> Running {
        unreachable!("keep-alive protocol uses run_reusable")
    }

    fn run_reusable(&self, mut request: ExchangeRequest, mut output: Sink) -> ReusableRunning {
        let turn = self.calls.fetch_add(1, Ordering::SeqCst);
        let stale_after_partial_read = self.stale_after_partial_read;
        Box::pin(async move {
            use tokio::io::AsyncReadExt;

            if turn == 0 {
                output
                    .head(Head {
                        status: StatusCode::OK,
                        headers: http::HeaderMap::new(),
                        content_length: Some(0),
                    })
                    .await
                    .map_err(|_| ExchangeError::Failed)?;
                output.finish().await.map_err(|_| ExchangeError::Failed)?;
                return Ok(Some(request.stream));
            }
            if !stale_after_partial_read {
                // Early rejection after inspecting environment without waiting for stalled input.
                output
                    .head(Head {
                        status: StatusCode::UNAUTHORIZED,
                        headers: http::HeaderMap::new(),
                        content_length: Some(6),
                    })
                    .await
                    .map_err(|_| ExchangeError::Failed)?;
                output.body(b"denied").await.map_err(|_| ExchangeError::Failed)?;
                output.finish().await.map_err(|_| ExchangeError::Failed)?;
                return Ok(None);
            }
            if turn == 1 {
                let mut prefix = [0u8; 12];
                request
                    .input
                    .read_exact(&mut prefix)
                    .await
                    .map_err(|_| ExchangeError::Failed)?;
                assert_eq!(&prefix, b"0123456789ab");
                return Err(ExchangeError::StaleTransport);
            }
            let mut all = Vec::new();
            request
                .input
                .read_to_end(&mut all)
                .await
                .map_err(|_| ExchangeError::Failed)?;
            assert_eq!(all, b"0123456789abcdefghijklmnopqrstuv");
            output
                .head(Head {
                    status: StatusCode::OK,
                    headers: http::HeaderMap::new(),
                    content_length: Some(2),
                })
                .await
                .map_err(|_| ExchangeError::Failed)?;
            output.body(b"ok").await.map_err(|_| ExchangeError::Failed)?;
            output.finish().await.map_err(|_| ExchangeError::Failed)?;
            Ok(Some(request.stream))
        })
    }
}

#[tokio::test]
async fn network_backend_pooled_exchange_does_not_block_early_response_on_stalled_upload() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let accept_task = tokio::spawn(async move {
        let (_socket, _) = listener.accept().await.unwrap();
        std::future::pending::<()>().await;
    });

    let calls = Arc::new(AtomicUsize::new(0));
    let factory = NetworkFactory(Arc::new(PooledTestProtocol {
        calls: calls.clone(),
        stale_after_partial_read: false,
    }));
    let target = addr.to_string();
    let backend = factory
        .prepare(BackendConfig {
            concurrency: 4,
            process_limit: None,
            target: &target,
            config_root: std::path::Path::new("."),
            root: ".",
            script: "Cargo.toml",
            remote_root: None,
        })
        .unwrap();

    // Warm the pool with an initial GET.
    let mut warm_env = gatel_cgi_protocol::environment::Environment::new(1024);
    warm_env.insert("REQUEST_METHOD", b"GET").unwrap();
    let (warm_tx, mut warm_rx) = mpsc::channel(4);
    let warm_done = Arc::new(std::sync::atomic::AtomicU8::new(EXPECT_HEAD));
    backend
        .run(
            Invocation {
                input: Box::new(tokio::io::empty()),
                environment: warm_env,
                length: 0,
                head_request: false,
                deadline: tokio::time::Instant::now() + Duration::from_secs(5),
                idle_timeout: Duration::from_secs(5),
                max_request: 1024 * 1024,
            },
            Sink {
                sender: warm_tx,
                completion: warm_done,
            },
        )
        .await
        .unwrap();
    assert!(matches!(warm_rx.recv().await, Some(Message::Head(_))));

    // Second invocation reuses the pooled socket with a 1024-byte body whose reader stalls.
    let (stalled_reader, _stalled_writer) = tokio::io::duplex(64);
    let mut env = gatel_cgi_protocol::environment::Environment::new(1024);
    env.insert("REQUEST_METHOD", b"POST").unwrap();
    let (tx, mut rx) = mpsc::channel(4);
    let done = Arc::new(std::sync::atomic::AtomicU8::new(EXPECT_HEAD));
    tokio::time::timeout(
        Duration::from_millis(500),
        backend.run(
            Invocation {
                input: Box::new(stalled_reader),
                environment: env,
                length: 1024,
                head_request: false,
                deadline: tokio::time::Instant::now() + Duration::from_secs(5),
                idle_timeout: Duration::from_secs(5),
                max_request: 1024 * 1024,
            },
            Sink {
                sender: tx,
                completion: done,
            },
        ),
    )
    .await
    .expect("pooled invocation must not wait for stalled upload before invoking protocol")
    .unwrap();

    match rx.recv().await {
        Some(Message::Head(head)) => assert_eq!(head.status, StatusCode::UNAUTHORIZED),
        _ => panic!("expected early 401 head"),
    }
    match rx.recv().await {
        Some(Message::Body(body)) => assert_eq!(body, Bytes::from_static(b"denied")),
        _ => panic!("expected early body"),
    }
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    accept_task.abort();
}

#[tokio::test]
async fn network_backend_replays_captured_prefix_and_remaining_stream_on_idempotent_stale_retry() {
    use tokio::io::AsyncWriteExt;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let accept_task = tokio::spawn(async move {
        let (_first, _) = listener.accept().await.unwrap();
        let (_second, _) = listener.accept().await.unwrap();
        std::future::pending::<()>().await;
    });

    let calls = Arc::new(AtomicUsize::new(0));
    let factory = NetworkFactory(Arc::new(PooledTestProtocol {
        calls: calls.clone(),
        stale_after_partial_read: true,
    }));
    let target = addr.to_string();
    let backend = factory
        .prepare(BackendConfig {
            concurrency: 4,
            process_limit: None,
            target: &target,
            config_root: std::path::Path::new("."),
            root: ".",
            script: "Cargo.toml",
            remote_root: None,
        })
        .unwrap();

    let mut warm_env = gatel_cgi_protocol::environment::Environment::new(1024);
    warm_env.insert("REQUEST_METHOD", b"GET").unwrap();
    let (warm_tx, _warm_rx) = mpsc::channel(4);
    backend
        .run(
            Invocation {
                input: Box::new(tokio::io::empty()),
                environment: warm_env,
                length: 0,
                head_request: false,
                deadline: tokio::time::Instant::now() + Duration::from_secs(5),
                idle_timeout: Duration::from_secs(5),
                max_request: 1024 * 1024,
            },
            Sink {
                sender: warm_tx,
                completion: Arc::new(std::sync::atomic::AtomicU8::new(EXPECT_HEAD)),
            },
        )
        .await
        .unwrap();

    let (body_reader, mut body_writer) = tokio::io::duplex(64);
    let writer_task = tokio::spawn(async move {
        body_writer.write_all(b"0123456789ab").await.unwrap();
        tokio::task::yield_now().await;
        body_writer.write_all(b"cdefghijklmnopqrstuv").await.unwrap();
    });

    let mut put_env = gatel_cgi_protocol::environment::Environment::new(1024);
    put_env.insert("REQUEST_METHOD", b"PUT").unwrap();
    let (tx, mut rx) = mpsc::channel(4);
    backend
        .run(
            Invocation {
                input: Box::new(body_reader),
                environment: put_env,
                length: 32,
                head_request: false,
                deadline: tokio::time::Instant::now() + Duration::from_secs(5),
                idle_timeout: Duration::from_secs(5),
                max_request: 1024 * 1024,
            },
            Sink {
                sender: tx,
                completion: Arc::new(std::sync::atomic::AtomicU8::new(EXPECT_HEAD)),
            },
        )
        .await
        .unwrap();

    writer_task.await.unwrap();
    match rx.recv().await {
        Some(Message::Head(head)) => assert_eq!(head.status, StatusCode::OK),
        _ => panic!("expected 200 head"),
    }
    match rx.recv().await {
        Some(Message::Body(body)) => assert_eq!(body, Bytes::from_static(b"ok")),
        _ => panic!("expected body"),
    }
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    accept_task.abort();
}

#[derive(Debug)]
struct WireKeepAliveProtocol;

impl Protocol for WireKeepAliveProtocol {
    fn meta(&self) -> &'static DirectiveMeta {
        static META: DirectiveMeta = DirectiveMeta::terminal("wire-keepalive-cgi");
        &META
    }

    fn keep_alive(&self) -> bool {
        true
    }

    fn run(&self, _request: ExchangeRequest, _output: Sink) -> Running {
        unreachable!("keep-alive protocol uses run_reusable")
    }

    fn run_reusable(&self, mut request: ExchangeRequest, mut output: Sink) -> ReusableRunning {
        Box::pin(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};

            tokio::time::timeout(request.timeout, async {
                request
                    .stream
                    .write_all(b"Q")
                    .await
                    .map_err(|_| ExchangeError::Failed)?;
                request.stream.flush().await.map_err(|_| ExchangeError::Failed)?;
                let mut reply = [0u8; 1];
                request
                    .stream
                    .read_exact(&mut reply)
                    .await
                    .map_err(|_| ExchangeError::Failed)?;
                output
                    .head(Head {
                        status: StatusCode::OK,
                        headers: http::HeaderMap::new(),
                        content_length: Some(1),
                    })
                    .await
                    .map_err(|_| ExchangeError::Failed)?;
                output.body(&reply).await.map_err(|_| ExchangeError::Failed)?;
                output.finish().await.map_err(|_| ExchangeError::Failed)?;
                Ok(Some(request.stream))
            })
            .await
            .map_err(|_| ExchangeError::Timeout)?
        })
    }
}

#[tokio::test]
async fn idle_pool_reaper_releases_single_worker_backend_across_routes_without_checkout() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let accepts = Arc::new(AtomicUsize::new(0));
    let accepted = accepts.clone();

    // Single-worker server: dedicates its sole worker loop to one persistent TCP
    // connection until the client actually closes that socket, then accepts the next.
    let worker = tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let conn_no = accepted.fetch_add(1, Ordering::SeqCst) + 1;
            let mut req = [0u8; 1];
            loop {
                match socket.read(&mut req).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let tag = b'0' + (conn_no as u8);
                        if socket.write_all(&[tag]).await.is_err() {
                            break;
                        }
                    }
                }
            }
        }
    });

    let factory = NetworkFactory(Arc::new(WireKeepAliveProtocol));
    let target = addr.to_string();
    let cfg = BackendConfig {
        concurrency: 2,
        process_limit: None,
        target: &target,
        config_root: std::path::Path::new("."),
        root: ".",
        script: "Cargo.toml",
        remote_root: None,
    };
    let route_a = factory.prepare(cfg).unwrap();
    let route_b = factory.prepare(cfg).unwrap();

    // Route A sends one request with an 80ms idle TTL and then receives no more traffic.
    let mut env_a = gatel_cgi_protocol::environment::Environment::new(1024);
    env_a.insert("REQUEST_METHOD", b"GET").unwrap();
    let (tx_a, mut rx_a) = mpsc::channel(4);
    route_a
        .run(
            Invocation {
                input: Box::new(tokio::io::empty()),
                environment: env_a,
                length: 0,
                head_request: false,
                deadline: tokio::time::Instant::now() + Duration::from_secs(2),
                idle_timeout: Duration::from_millis(80),
                max_request: 1024,
            },
            Sink {
                sender: tx_a,
                completion: Arc::new(std::sync::atomic::AtomicU8::new(EXPECT_HEAD)),
            },
        )
        .await
        .unwrap();
    assert!(matches!(rx_a.recv().await, Some(Message::Head(h)) if h.status == StatusCode::OK));
    assert!(matches!(rx_a.recv().await, Some(Message::Body(b)) if b == Bytes::from_static(b"1")));

    // Keep `route_a` alive with zero further checkouts while `route_b` requests the
    // same single-worker backend. Route A's timer reaper must close the parked socket
    // after ~80ms so the worker accepts and serves Route B well before its 2s deadline.
    let started = tokio::time::Instant::now();
    let mut env_b = gatel_cgi_protocol::environment::Environment::new(1024);
    env_b.insert("REQUEST_METHOD", b"GET").unwrap();
    let (tx_b, mut rx_b) = mpsc::channel(4);
    route_b
        .run(
            Invocation {
                input: Box::new(tokio::io::empty()),
                environment: env_b,
                length: 0,
                head_request: false,
                deadline: tokio::time::Instant::now() + Duration::from_secs(2),
                idle_timeout: Duration::from_secs(5),
                max_request: 1024,
            },
            Sink {
                sender: tx_b,
                completion: Arc::new(std::sync::atomic::AtomicU8::new(EXPECT_HEAD)),
            },
        )
        .await
        .expect("Route B must succeed once Route A's idle connection expires proactively");
    assert!(started.elapsed() < Duration::from_secs(1));
    assert!(matches!(rx_b.recv().await, Some(Message::Head(h)) if h.status == StatusCode::OK));
    assert!(matches!(rx_b.recv().await, Some(Message::Body(b)) if b == Bytes::from_static(b"2")));
    assert_eq!(accepts.load(Ordering::SeqCst), 2);
    drop(route_a);
    drop(route_b);
    worker.abort();
}
