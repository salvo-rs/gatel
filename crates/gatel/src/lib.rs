//! Gateway facade. Embed gatel-engine directly to omit the CLI.
#![forbid(unsafe_code)]
pub use gatel_cli::cli_main;
pub use gatel_engine::{App, Host, NamedFile};
