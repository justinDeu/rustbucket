//! rb-mcp against real servers: rmcp servers in-process for the protocol,
//! the test server binary for processes, and fixture files for the config
//! shapes.

mod client;
mod diagnostics;
mod fixtures;
mod http;
mod process;
// Needs the `server` feature: `cargo test -p rb-mcp --features server`. A
// workspace build has it on, since the engine asks for it.
#[cfg(feature = "server")]
mod server;
mod support;
