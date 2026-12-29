//! Run an existing KDL configuration on the embedding application's runtime.
use std::path::PathBuf;
use std::sync::Arc;

use gatel_engine::Host;

#[tokio::main]
async fn main() -> Result<(), String> {
    let path = std::env::args_os()
        .nth(1)
        .ok_or("provide a KDL configuration path")?;
    let host = Arc::new(Host::new(PathBuf::from(path))?);
    let outcome = host.reload().await;
    let result = if host.configuration_status().is_serving() {
        tokio::signal::ctrl_c().await.map_err(|err| err.to_string())
    } else {
        Err(format!("gateway did not start: {outcome:?}"))
    };
    host.shutdown().await;
    result
}
