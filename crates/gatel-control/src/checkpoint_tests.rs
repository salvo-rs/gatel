use std::path::PathBuf;
use std::time::Duration;

use gatel_model::{BootId, Hasher, SourceId, SourceRev, SourceSnapshot};

use gatel_engine::App;
use gatel_model::Snapshot;
use gatel_plan::{Outcome, SourceWriteError};
use gatel_wal::CheckpointWriter;
use std::sync::{Arc, Mutex};

struct Fixture {
    app: Arc<App>,
    writer: Arc<Mutex<CheckpointWriter>>,
    snapshot: Snapshot,
    // Drop the app and writer handles before deleting their files on Windows.
    directory: Directory,
}

struct Directory(PathBuf);
impl std::ops::Deref for Directory {
    type Target = std::path::Path;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Fixture {
    fn new() -> Self {
        Self::with_sources([SourceId::file("main")])
    }

    fn with_sources(sources: impl IntoIterator<Item = SourceId>) -> Self {
        let directory = std::env::temp_dir().join(format!("gatel-checkpoint-submit-{}", BootId::generate()));
        let builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        let builder = {
            use std::os::unix::fs::DirBuilderExt;
            let mut builder = builder;
            builder.mode(0o700);
            builder
        };
        builder.create(&directory).unwrap();
        let app = Arc::new(App::with_sources(std::env::temp_dir(), sources).unwrap());
        let socket = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let text = format!(
            "global {{ http \"{}\"; }}\nsite \"*\" {{ route \"/\" {{ respond \"checkpoint\"; }} }}",
            socket.local_addr().unwrap()
        );
        app.binds.adopt(socket).unwrap();
        let (writer, previous) = CheckpointWriter::open(&directory, "fixture", &app.registry).unwrap();
        assert!(previous.is_none());
        Self {
            app,
            writer: Arc::new(Mutex::new(writer)),
            directory: Directory(directory),
            snapshot: snapshot(&text),
        }
    }
}

mod http_tests;

mod session_tests;

impl Drop for Directory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn snapshot(text: &str) -> Snapshot {
    let mut hash = Hasher::new();
    hash.update_str(text);
    Snapshot::new().with(SourceSnapshot::new(
        SourceId::file("main"),
        SourceRev(1),
        hash.finish(),
        gatel_kdl::lower(text, "fixture").unwrap(),
    ))
}

async fn assert_serving(app: &App) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let addresses = app.server.active_addresses().await;
    assert_eq!(addresses.len(), 1);
    let mut client = tokio::net::TcpStream::connect(addresses[0]).await.unwrap();
    client
        .write_all(b"GET / HTTP/1.1\r\nHost: fixture\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut response = String::new();
    client
        .take(16 * 1024)
        .read_to_string(&mut response)
        .await
        .unwrap();
    assert!(
        response.starts_with("HTTP/1.1 200") && response.ends_with("checkpoint"),
        "{response}"
    );
}
