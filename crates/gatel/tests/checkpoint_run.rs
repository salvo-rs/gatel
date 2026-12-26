#![cfg(feature = "admin-api")]

use std::path::PathBuf;
use std::process::Command;

struct Process(std::process::Child);

#[path = "support/checkpoint_restart.rs"]
mod restart;
impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn serving(address: std::net::SocketAddr, body: &str) -> bool {
    use std::io::{Read, Write};
    let result = (|| -> std::io::Result<String> {
        let timeout = std::time::Duration::from_millis(200);
        let mut stream = std::net::TcpStream::connect_timeout(&address, timeout)?;
        stream.set_read_timeout(Some(timeout))?;
        stream.set_write_timeout(Some(timeout))?;
        stream.write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")?;
        let mut response = String::new();
        stream.take(16 * 1024).read_to_string(&mut response)?;
        Ok(response)
    })();
    result.is_ok_and(|text| text.starts_with("HTTP/1.1 200") && text.ends_with(body))
}

#[test]
fn live_checkpoint_process_serves_old_generation_until_storage_recovers() {
    use std::process::Stdio;
    use std::time::{Duration, Instant};
    let directory = Directory::new();
    let socket = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = socket.local_addr().unwrap();
    let root = directory.0.join("main.kdl");
    let config = format!(
        "global {{ http \"{address}\"; }}\nsite \"*\" {{ route \"/\" {{ respond \"checkpoint-cli\"; }} }}"
    );
    std::fs::write(&root, &config).unwrap();
    drop(socket);
    let mut process = Process(
        Command::new(env!("CARGO_BIN_EXE_gatel"))
            .arg("run")
            .arg(&root)
            .arg("--checkpoint-journal")
            .arg(&directory.0)
            .args(["--checkpoint-instance", "fixture"])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(15);
    let path = directory.0.join("checkpoint.bin");
    while !path.is_file() || !serving(address, "checkpoint-cli") {
        assert!(
            process.0.try_wait().unwrap().is_none(),
            "server exited before readiness"
        );
        assert!(Instant::now() < deadline, "server did not become ready");
        std::thread::sleep(Duration::from_millis(20));
    }
    let saved = std::fs::read(&path).unwrap();
    // Another real CLI cannot acquire this live process's writer lock.
    assert_eq!(directory.run("fixture").status.code(), Some(3));
    let backup = directory.0.join("confirmed.bin");
    std::fs::rename(&path, &backup).unwrap();
    std::fs::create_dir(&path).unwrap();
    let updated = config.replace("checkpoint-cli", "checkpoint-new");
    // Wait for the actual watcher error before checking the live endpoint.
    let (seen, errors) = std::sync::mpsc::channel();
    let stderr = process.0.stderr.take().unwrap();
    std::thread::spawn(move || {
        use std::io::BufRead;
        for line in std::io::BufReader::new(stderr).lines().map_while(Result::ok) {
            if line.contains("checkpoint not replaced") {
                let _ = seen.send(());
            }
        }
    });
    std::fs::write(&root, &updated).unwrap();
    errors
        .recv_timeout(Duration::from_secs(15))
        .expect("watcher did not report failed save");
    assert!(process.0.try_wait().unwrap().is_none());
    assert!(serving(address, "checkpoint-cli"));
    assert_eq!(std::fs::read(&backup).unwrap(), saved);
    std::fs::remove_dir(&path).unwrap();
    std::fs::rename(&backup, &path).unwrap();
    // Retry exactly the failed snapshot, without a new revision.
    std::fs::write(&root, &updated).unwrap();
    let deadline = Instant::now() + Duration::from_secs(15);
    while !serving(address, "checkpoint-new") {
        assert!(process.0.try_wait().unwrap().is_none());
        assert!(
            Instant::now() < deadline,
            "recovered storage never received a retry"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let confirmed = std::fs::read(&path).unwrap();
    assert_ne!(confirmed, saved);
    drop(process);
    std::fs::write(&root, "site {").unwrap();
    let restored = directory.run("fixture");
    assert!(
        restored.status.success(),
        "{}",
        String::from_utf8_lossy(&restored.stderr)
    );
    assert_eq!(std::fs::read(&path).unwrap(), confirmed);
}

struct Directory(PathBuf);
impl Directory {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "gatel-checkpoint-cli-{}",
            gatel_model::BootId::generate()
        ));
        let builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        let builder = {
            use std::os::unix::fs::DirBuilderExt;
            let mut builder = builder;
            builder.mode(0o700);
            builder
        };
        builder.create(&path).unwrap();
        Self(path)
    }

    fn run(&self, instance: &str) -> std::process::Output {
        Command::new(env!("CARGO_BIN_EXE_gatel"))
            .arg("run")
            .arg(self.0.join("main.kdl"))
            .args(["--dry-run", "--checkpoint-journal"])
            .arg(&self.0)
            .args(["--checkpoint-instance", instance])
            .output()
            .unwrap()
    }
}
impl Drop for Directory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn explicit_checkpoint_run_saves_restores_and_rejects_foreign_identity() {
    let directory = Directory::new();
    let socket = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = socket.local_addr().unwrap();
    std::fs::write(
        directory.0.join("main.kdl"),
        format!(
            "global {{ http \"{address}\"; }}\nsite \"*\" {{ route \"/\" {{ respond \"checkpoint-cli\"; }} }}"
        ),
    )
    .unwrap();
    drop(socket);
    let first = directory.run("fixture");
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    assert!(String::from_utf8_lossy(&first.stdout).contains("checkpoint confirmed"));
    let checkpoint = std::fs::read(directory.0.join("checkpoint.bin")).unwrap();
    let log = std::fs::read(directory.0.join("intent.log")).unwrap();
    std::fs::write(directory.0.join("main.kdl"), "site {").unwrap();
    let restored = directory.run("fixture");
    assert!(
        restored.status.success(),
        "{}",
        String::from_utf8_lossy(&restored.stderr)
    );
    assert_eq!(
        std::fs::read(directory.0.join("checkpoint.bin")).unwrap(),
        checkpoint
    );
    let foreign = directory.run("foreign");
    assert_eq!(foreign.status.code(), Some(3));
    assert_eq!(
        std::fs::read(directory.0.join("checkpoint.bin")).unwrap(),
        checkpoint
    );
    assert_eq!(std::fs::read(directory.0.join("intent.log")).unwrap(), log);
}

#[test]
fn checkpoint_cli_requires_pair_and_conflicts_with_readonly_bootstrap() {
    for args in [
        vec!["run", "--checkpoint-journal", "unused"],
        vec!["run", "--checkpoint-instance", "fixture"],
        vec![
            "run",
            "--checkpoint-journal",
            "unused",
            "--checkpoint-instance",
            "fixture",
            "--bootstrap-journal",
            "unused",
            "--bootstrap-instance",
            "fixture",
        ],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_gatel"))
            .args(args)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2));
    }
}
