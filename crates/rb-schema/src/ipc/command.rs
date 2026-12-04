//! What a client sends with a command or a message that the scripting layer
//! reads too.

use serde::{Deserialize, Serialize};

/// What kind of client ran a command.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandOrigin {
    /// The terminal UI.
    Tui,
    /// A headless run.
    Headless,
    /// Any other client of the daemon.
    #[default]
    Client,
}

/// A single `@file` mention carried on `SendMessage`. The daemon turns each
/// of these into a `ContentBlock::FileMention` on the user message.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MentionPayload {
    pub path: String,
    pub content: String,
    pub line_count: usize,
    #[serde(default)]
    pub truncated: bool,
    #[serde(default)]
    pub original_bytes: u64,
    /// An MCP server whose resource this mention names. `path` is then the
    /// resource URI and the daemon reads it: `content` is not used.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server: Option<String>,
}
