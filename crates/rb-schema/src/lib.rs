//! The data types every part of the program shares: serde only, naming no
//! other module of the crate.

pub mod agent_label;
pub mod agent_message;
pub mod approval;
pub mod auto_review;
pub mod config;
pub mod config_compaction;
pub mod config_mcp;
pub mod config_permissions;
pub mod config_tools;
pub mod config_ui;
pub use agent_label::agent_focus;
pub mod diagrams;
pub mod event;
pub mod hook;
pub mod ipc;
pub mod job;
pub mod knob;
pub mod model;
pub mod plugin;
pub mod prompt;
pub mod question;
pub mod registry;
pub mod session;
pub mod settings;
pub mod status;
pub mod time;
pub mod tool;
pub mod transcript;
pub mod usage;

/// The version of the session format: the log a session is stored in
/// (`rb_agent::session::log`, its header carries the number) and the record
/// it replays to. A log written under a higher number is refused, not read
/// as if it were this one. Version 3: one directory per session, and a
/// title record that names its source. Version 2 logs replay as they are.
pub const SESSION_FORMAT_VERSION: u32 = 3;

#[cfg(test)]
mod golden_tests;
