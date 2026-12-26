# Embedding Gatel

Add these dependencies to the host application. The engine does not start its own
runtime, install a process logger, register signal handlers or watch files.

~~~toml
[dependencies]
gatel-engine = { version = "0.2.0", default-features = false }
tokio = { version = "1", features = ["macros", "rt-multi-thread", "signal"] }
~~~

[An executable example](examples/embedded.rs) starts the host on an existing
runtime. Run it in this workspace with
`cargo run --locked -p gatel-engine --example embedded -- examples/minimal.kdl`.
To supply in-memory inputs, see the [integration test](tests/embedding.rs).
For several independently managed inputs, use Host::with_sources and issue
a source_writer for each authorized identity. An external host must use the
same checkpoint policy for every writer if durability is required.

The minimal host includes the core directives. To add standard functionality,
enable any of `files`, `compress`, `auth`, `cache` and `ratelimit` on
gatel-engine. Default builds include all five. File serving can select stored
compressed variants even with the dynamic encoder disabled.

For controllers, `reload_kdl_if` checks the whole observed version. Use
`reload_kdl_scoped_if` with `WriteScope::Source` or `WriteScope::Namespace`
to tolerate intervening edits outside the bound source or namespace. Writers
still check the current boot identity and validate the entire candidate.
