//! Commands of the daemon: what a client lists with `ListCommands` and runs
//! with `RunCommand`.
//!
//! A command is a built-in (`compact`), a skill, a prompt an MCP server
//! offers, or one that a plugin or the user's files register, in Lua
//! (`rb.commands.register`) or as a Markdown prompt file (`commands/*.md`).
//! Behavior commands live here, so a headless client runs them as the TUI
//! does. Commands that only change how the TUI looks stay in the TUI
//! (`rb.ui.command`), and the TUI's palette lists both.

pub mod catalog;
pub mod markdown;
pub mod mentions;
pub mod registry;

pub use registry::{
    Action, ArgSpec, CommandRegistry, CommandSpec, NAMED_SOURCES, Registered, SharedRegistry,
    full_name,
};

use rb_schema::hook::NoteSpec;

/// A turn a Lua command asked for with `ctx.submit`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Submission {
    pub text: String,
    /// Paths of files to attach to the message, read by the daemon.
    pub mentions: Vec<String>,
}

/// What a running Lua command tells the engine.
#[derive(Clone, Debug)]
pub enum Effect {
    /// `ctx.reply`: shown to the user at once.
    Reply(String),
    /// `ctx.submit`: starts a user turn once the command has returned.
    Submit(Submission),
    /// `ctx.inject`: a note for the session's next request.
    Inject(NoteSpec),
    /// `ctx.set_title`.
    SetTitle(String),
    /// `ctx.compact`: a compaction runs once the command has returned, with
    /// these words for the summary.
    Compact(Option<String>),
}
