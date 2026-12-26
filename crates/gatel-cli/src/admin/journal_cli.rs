//! Offline diagnostic: bounded replay and compile, never runtime preparation.
use std::io;
use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;

use gatel_wal::inspect;

pub(crate) mod compact;

#[derive(clap::Args)]
pub(crate) struct Options {
    /// Existing private directory containing writer.lock and intent.log.
    #[arg(long)]
    directory: PathBuf,
    /// Stable deployment identity used when the journal was initialized (not a secret).
    #[arg(long)]
    instance: String,
}

pub(crate) fn run(options: Options) -> ExitCode {
    let result = gatel_engine::registry()
        .map_err(io::Error::other)
        .and_then(|registry| inspect(&options.directory, &options.instance, &registry));
    match result {
        Ok((report, code)) => {
            if io::stdout().lock().write_all(report.as_bytes()).is_err() {
                eprintln!("gatel: cannot write journal inspection report");
                return ExitCode::from(crate::RUNTIME_FAILURE);
            }
            ExitCode::from(code)
        }
        Err(_) => {
            // Do not print raw registry/decoder/I/O diagnostics: neither source
            // content, caller-controlled identity nor paths belong in this report.
            eprintln!(
                "gatel: journal inspection failed; check existing files, identity, permissions, writer lock, integrity and build compatibility"
            );
            ExitCode::from(crate::RUNTIME_FAILURE)
        }
    }
}
