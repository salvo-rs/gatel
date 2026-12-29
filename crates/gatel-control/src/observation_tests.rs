use std::path::PathBuf;
use std::sync::Arc;

use gatel_engine::App;
use gatel_model::{SourceId, SourceRev};
use gatel_plan::Outcome;
mod phase;

#[tokio::test]
async fn named_file_sources_publish_reload_and_keep_lkg_on_failed_observation() {
    use std::time::Duration;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let _total = phase::Phase::new("total");
    let setup = phase::Phase::new("setup");
    struct Directory(PathBuf);
    impl Drop for Directory {
        fn drop(&mut self) {
            phase::run("fixture.cleanup", || {
                let _ = std::fs::remove_dir_all(&self.0);
            });
        }
    }
    let directory =
        Directory(std::env::temp_dir().join(format!("gatel-multi-file-{}", gatel_model::BootId::generate())));
    std::fs::create_dir(&directory.0).unwrap();
    let root = directory.0.join("gatel.kdl");
    let extra = directory.0.join("routes.kdl");
    let socket = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = socket.local_addr().unwrap();
    std::fs::write(&root, format!("global {{ http \"{address}\"; }}")).unwrap();
    let config = |body: &str| format!("site \"*\" {{ route \"/\" {{ respond \"{body}\"; }} }}");
    std::fs::write(&extra, config("first")).unwrap();
    let app = Arc::new(
        App::new_with_files(root, vec![format!("routes={}", extra.display()).parse().unwrap()]).unwrap(),
    );
    app.binds.adopt(socket).unwrap();
    drop(setup);
    let request = |label| async move {
        phase::wait(label, Duration::from_secs(3), async {
            let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
            stream
                .write_all(b"GET / HTTP/1.1\r\nHost: example.com\r\nConnection: close\r\n\r\n")
                .await
                .unwrap();
            let mut bytes = Vec::new();
            stream.read_to_end(&mut bytes).await.unwrap();
            String::from_utf8(bytes).unwrap()
        })
        .await
    };
    assert!(matches!(
        phase::wait("initial.attempt", Duration::from_secs(20), app.reload()).await,
        Outcome::Started { .. }
    ));
    assert!(request("initial.http").await.ends_with("first"));
    phase::run("invalid.write", || std::fs::write(&extra, "site {\n").unwrap());
    assert!(matches!(
        phase::wait("invalid.attempt", Duration::from_secs(20), app.reload()).await,
        Outcome::Rejected(_)
    ));
    assert!(request("invalid.http").await.ends_with("first"));
    phase::run("recovery.write", || {
        std::fs::write(&extra, config("second")).unwrap()
    });
    assert!(matches!(
        phase::wait("recovery.attempt", Duration::from_secs(20), app.reload()).await,
        Outcome::Reloaded { .. }
    ));
    assert!(request("recovery.http").await.ends_with("second"));
    assert_eq!(
        app.published_for_test()
            .unwrap()
            .revs
            .get(&SourceId::file("main")),
        Some(SourceRev(1))
    );
    assert_eq!(
        app.published_for_test()
            .unwrap()
            .revs
            .get(&SourceId::file("routes")),
        Some(SourceRev(2))
    );
    assert!(matches!(
        phase::wait("noop.attempt", Duration::from_secs(20), app.reload()).await,
        Outcome::NoOp { .. }
    ));
    // Exercise the real watcher loop, including its polling fallback. Do not
    // require a particular OS notification delivery order or timing.

    let watcher = tokio::spawn(crate::watch::reload_on_change(app.clone()));
    struct StopWatcher(tokio::task::AbortHandle);
    impl Drop for StopWatcher {
        fn drop(&mut self) {
            self.0.abort();
        }
    }
    let _stop_watcher = StopWatcher(watcher.abort_handle());
    phase::run("watch.write", || {
        std::fs::write(&extra, config("watched")).unwrap()
    });
    phase::wait("watch.reload", Duration::from_secs(12), async {
        loop {
            if request("watch.http").await.ends_with("watched") {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await;
    // A new child directory, not subscribed when the watcher started.
    let external = directory.0.join("imported");
    let import_setup = phase::Phase::new("import.setup");
    std::fs::create_dir(&external).unwrap();
    let imported = external.join("routes.kdl");
    std::fs::write(&imported, config("external-first")).unwrap();
    std::fs::write(&extra, "import \"imported/routes.kdl\"\n").unwrap();
    drop(import_setup);
    for body in ["external-first", "external-second"] {
        if body == "external-second" {
            phase::run("import.write", || {
                std::fs::write(&imported, config(body)).unwrap()
            });
        }
        phase::wait(body, Duration::from_secs(12), async {
            while !request("import.http").await.ends_with(body) {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        })
        .await;
    }
    watcher.abort();
    assert!(
        phase::wait("watcher.join", Duration::from_secs(20), watcher)
            .await
            .unwrap_err()
            .is_cancelled()
    );
    assert_eq!(
        app.published_for_test()
            .unwrap()
            .revs
            .get(&SourceId::file("routes")),
        Some(SourceRev(5))
    );
    phase::wait("app.shutdown", Duration::from_secs(20), app.shutdown()).await;
}

#[tokio::test]
async fn watcher_shutdown_interrupts_initial_discovery_wait() {
    use std::future::Future;
    use std::task::{Context, Waker};
    let app = Arc::new(App::new(PathBuf::from("watch-stop-unread/root.kdl")).unwrap());
    // A discovery task cannot acquire the execution slot yet.
    let slot = app.discovery_slots().acquire_owned().await.unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let mut watcher = Box::pin(crate::watch::reload_until(app.clone(), async {
        let _ = stopped.await;
    }));
    let mut cx = Context::from_waker(Waker::noop());
    assert!(watcher.as_mut().poll(&mut cx).is_pending());
    stop.send(()).unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(1), watcher)
        .await
        .unwrap();
    assert!(!app.has_previous_file());
    assert_eq!(app.discovery_slots().available_permits(), 0);
    drop(slot);
    app.shutdown().await;
}
