//! The Gatel command line.
//!
//! Exit codes are a contract, because scripts read them:
//! 0 success, 1 configuration rejected or recovery needs coordination, 2 misuse,
//! 3 the gateway could not run.

#![forbid(unsafe_code)]

fn main() -> std::process::ExitCode {
    gatel::cli_main()
}
