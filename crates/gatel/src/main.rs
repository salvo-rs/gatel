//! The Gatel command line.
//!
//! Exit codes are a contract, because scripts read them:
//! 0 success, 1 configuration rejected or recovery needs coordination, 2 misuse,
//! 3 the gateway could not run.

#![forbid(unsafe_code)]

// Use per-thread allocation on the static Linux binary. Embedders choose
// their own allocator, so this belongs only to the CLI entry point.
#[cfg(all(target_os = "linux", target_env = "musl"))]
#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn main() -> std::process::ExitCode {
    gatel::cli_main()
}
