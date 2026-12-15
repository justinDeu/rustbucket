//! The `rustbucket` binary's library: the command line, the composition root and the
//! daemon-facing commands. `main.rs` calls [`main`].

mod bundle;
mod cli;
mod cmd;
mod development;
mod handoff_cmd;
mod logging;
mod run;
mod selfdev_mode;
mod server_cmd;
mod update;
mod version;

pub use cmd::plugin_test::run_specs;
pub use run::main;
