//! Embedded gateway lifecycle on the caller's Tokio runtime.
#![forbid(unsafe_code)]
mod app;
mod file_sources;
mod plugins;

pub use app::{
    App as Host, App, AppSourceWriter, DrainError, EndpointAdminSummary, EndpointDrainStatus,
    UpstreamAdminSummary,
};
#[cfg(feature = "admin-api")]
pub use app::{CheckpointRecoveryError, CheckpointSession};
pub use file_sources::NamedFile;
pub use gatel_plan::WriteScope;
pub use plugins::registry;
