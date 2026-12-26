//! Configuration transactions, publication and compatibility exports for the compiler.
//! Offline consumers can depend directly on gatel-compile.
#![forbid(unsafe_code)]
pub mod generation;
pub mod publication;
pub use gatel_compile::*;
#[cfg(test)]
use gatel_plugin_runtime::blocking;
pub use generation::{
    Committed, ConfigurationCapture, Conflict, Failure, GenerationStore, Outcome, Preparation,
    RestoreIntentError, SourceWriteError, SourceWriter, StaleReason, Status, Submission, Version, WriteScope,
};
