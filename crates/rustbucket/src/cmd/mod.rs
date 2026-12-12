//! Subcommands that are clients of the daemon or of the session files: they
//! sit above every other module.

pub mod acp;
pub mod doc;
pub mod grants;
pub mod health;
pub mod live;
pub mod mcp;
pub mod plugin_test;
pub mod prompt;
pub mod run;
pub mod send;
pub mod sessions;
pub mod trust;
pub mod types;
#[cfg(feature = "tui")]
pub mod ui_inspect;
