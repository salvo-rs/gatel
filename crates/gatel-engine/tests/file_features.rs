//! The files-only build must negotiate existing siblings without a dynamic encoder.
#![cfg(feature = "files")]

use std::path::PathBuf;
use std::sync::Arc;

use gatel_engine::Host;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

struct Root(PathBuf);
impl Drop for Root {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[tokio::test]
async fn priority_selects_precompressed_file_with_both_predicates_present() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let root = Root(std::env::temp_dir().join(format!("gatel-variants-{}", gatel_model::BootId::generate())));
    std::fs::create_dir(&root.0).unwrap();
    std::fs::write(root.0.join("sample.txt"), "identity").unwrap();
    std::fs::write(root.0.join("sample.txt.br"), "stored-sibling").unwrap();
    let config = root.0.join("main.kdl");
    std::fs::write(&config,format!(r#"global {{ http "{addr}" }}
site "example.test" {{
    route "/sample.txt" id="a" {{ match query="debug"; respond "debug" }}
    route "/sample.txt" id="z" priority=5 {{ match header="x-files"; file-server root="." precompressed=#true }}
}}"#)).unwrap();
    let host = Arc::new(Host::new(config).unwrap());
    host.binds.adopt(listener).unwrap();
    let result = host.reload().await;
    assert!(
        matches!(result, gatel_plan::Outcome::Started { .. }),
        "{result:?}"
    );
    for (header, expected) in [("X-Files: yes\r\n", "stored-sibling"), ("", "debug")] {
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        stream.write_all(format!("GET /sample.txt?debug HTTP/1.1\r\nHost: example.test\r\n{header}Accept-Encoding: br\r\nConnection: close\r\n\r\n").as_bytes()).await.unwrap();
        let mut response = String::new();
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            stream.read_to_string(&mut response),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(response.ends_with(expected), "{response}");
        assert_eq!(
            response.to_ascii_lowercase().contains("content-encoding: br"),
            !header.is_empty()
        );
    }
    host.shutdown().await;
}
