//! Command-line adapters to the control plane and offline recovery store.
pub(crate) mod bootstrap;
pub(crate) mod cli;
pub(crate) mod journal_cli;
pub(crate) use gatel_control::admin::{AdminApi, digest, server, validate_token};
#[cfg(test)]
mod bootstrap_tests;
