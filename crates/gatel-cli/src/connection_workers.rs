//! Optional independent I/O drivers for long-lived HTTP connections.
use std::num::NonZeroUsize;
use std::sync::Arc;

use tokio::runtime::{Builder, Runtime};

pub(super) fn start(app: &mut super::App) -> Result<Vec<Runtime>, String> {
    let Some(value) = std::env::var_os("GATEL_HTTP_WORKERS") else {
        return Ok(Vec::new());
    };
    let count = value
        .to_str()
        .and_then(|s| s.parse::<NonZeroUsize>().ok())
        .ok_or("GATEL_HTTP_WORKERS must be a positive integer")?;
    let server = Arc::get_mut(&mut app.server).ok_or("HTTP server already shared at startup")?;
    let local_reuse = match std::env::var("GATEL_HTTP_LOCAL_REUSE").as_deref() {
        Err(std::env::VarError::NotPresent) | Ok("0") => false,
        Ok("1") => true,
        _ => return Err("GATEL_HTTP_LOCAL_REUSE must be 0 or 1".into()),
    };
    server.set_worker_local_reuse(local_reuse);
    let mut workers = Vec::new();
    for index in 0..count.get() {
        let worker = Builder::new_multi_thread()
            .worker_threads(1)
            .thread_name(format!("gatel-http-{index}"))
            .enable_all()
            .build()
            .map_err(|error| format!("cannot start HTTP worker {index}: {error}"))?;
        workers.push(worker);
    }
    server.set_connection_workers(workers.iter().map(|worker| worker.handle().clone()).collect());
    Ok(workers)
}
