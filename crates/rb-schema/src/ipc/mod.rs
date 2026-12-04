//! The DTOs of the socket protocol that crates below the engine name too:
//! the turn list (`TurnInfo`, which the session log rewinds by) and the
//! other listings of `info`, the MCP server types `rb-mcp` reports, and what
//! the scripting layer (`rb-script`) reads and writes: a command's origin and
//! mentions, a notice's level and the development DTOs.
//!
//! The protocol itself, the requests, events, handshake and framing, is the
//! `rb-ipc` crate, which re-exports these.

mod command;
pub mod development;
mod info;
mod mcp;
mod notice;

pub use command::{CommandOrigin, MentionPayload};
pub use info::{
    AgentInfo, AgentRunStatus, ChildFileChange, CommandArgInfo, CommandComplete, CommandInfo,
    CommandKind, HistoryOp, HistoryRefusal, PermissionModeInfo, PipelineInfo, PipelineNodeInfo,
    RunChanges, RunInfo, TurnInfo, WorkspaceRootInfo, WorkspaceRootOrigin,
};
pub use mcp::{
    McpAction, McpPromptArgument, McpPromptInfo, McpResourceInfo, McpServerInfo, McpServerState,
    ServedToolStatus,
};
pub use notice::NoticeLevel;
