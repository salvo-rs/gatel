//! Exercise only the public library API. No process, global subscriber or
//! temporary configuration file is required to serve a prepared snapshot.
use std::sync::Arc;

use gatel_engine::Host;
use gatel_model::{Hasher, Snapshot, SourceId, SourceRev, SourceSnapshot};
use gatel_plan::Outcome;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[tokio::test]
async fn host_owns_the_runtime_and_the_inherited_socket() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let input = format!(
        r#"global {{ http "{address}" }}
site "*" {{
    route "/" id="visible" {{
        match not-header="x-hide"
        respond "embedded"
    }}
    route "/" id="hidden" {{
        match header="x-hide"
        respond "hidden"
    }}
}}"#
    );
    let mut hash = Hasher::new();
    hash.update_str(&input);
    let snapshot = Snapshot::new().with(SourceSnapshot::new(
        SourceId::file("main"),
        SourceRev(1),
        hash.finish(),
        gatel_kdl::lower(&input, "embedded").unwrap(),
    ));
    let app = Arc::new(Host::from_snapshot(std::env::temp_dir(), snapshot).unwrap());
    app.binds.adopt(listener).unwrap();
    assert!(!app.watches_configuration());
    let outcome = app.reload().await;
    assert!(matches!(outcome, Outcome::Started { .. }), "{outcome:?}");
    for (extra, expected) in [("", "embedded"), ("X-Hide: yes\r\n", "hidden")] {
        let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
        stream
            .write_all(
                format!("GET / HTTP/1.1\r\nHost: local\r\n{extra}Connection: close\r\n\r\n").as_bytes(),
            )
            .await
            .unwrap();
        let mut response = String::new();
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            stream.read_to_string(&mut response),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(response.ends_with(expected), "{response}");
    }
    app.shutdown().await;
    assert!(app.server.active_addresses().await.is_empty());
    assert!(app.server.blocking_executor().snapshot().closed);
}
