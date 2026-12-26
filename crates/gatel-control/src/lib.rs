//! Control-plane adapters for an embedded Gatel host.
#![forbid(unsafe_code)]
#[cfg(feature = "admin-api")]
pub mod admin;
pub mod watch;

#[cfg(all(test, feature = "admin-api"))]
mod checkpoint_tests;
#[cfg(test)]
mod observation_tests;
#[cfg(all(test, feature = "admin-api"))]
mod status_progress_tests;
