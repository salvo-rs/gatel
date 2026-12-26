# Offline compiler

Use `normalize(&snapshot, &registry)` to validate a format-neutral input and
`compile(Arc::new(spec), &registry)` to build an immutable plan. Supply decoded
nodes through gatel-model and register schema implementations through
gatel-plugin-api. Compilation never activates handlers or opens a listener.

Run `cargo build --locked -p gatel-compile --target wasm32-unknown-unknown` to
check the standalone Rust library on WebAssembly. The existing gatel-plan API
re-exports the compiler and adds transaction and publication support.

The compiler has no direct procedural macro dependency. The model's BLAKE3
dependency uses constant_time_eq, whose build script uses rustversion on
the build host.
