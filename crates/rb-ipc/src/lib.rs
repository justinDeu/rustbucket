//! The socket protocol: the handshake and the messages of each side, every
//! request a client sends, every event the daemon sends back, the DTOs they
//! carry, the line framing, and the session stream of protocol 2 (`stream`).
//!
//! The protocol changes in most feature commits, so it is a crate of its own
//! above `rb-schema`: an edit here rebuilds the engine, the daemon and the
//! clients, not the providers, the tools or the turn loop. The few DTOs those
//! crates name (`TurnInfo`, the MCP server types) stay in `rb_schema::ipc`.
//!
//! Those DTOs and the transcript, approval, job, session, model and usage
//! types travel inside requests and events, so this crate re-exports them
//! for clients.

mod codec;
pub mod development;
mod diagnostics;
pub use development::*;
mod event;
mod input;
pub mod live;
mod provider;
mod request;
mod search;
mod settings;
pub mod stream;
pub mod swap;
mod team;
pub mod ui_inspection;
mod wire;

pub use codec::{MAX_FRAME_BYTES, decode_line, encode_frame, encode_line, frame_size};
pub use event::{
    BranchRelation, CodeRestore, ErrorCode, HistoryBranch, ModeStamp, ServerEvent, SessionWork,
    SkippedPath, TURN_IN_PROGRESS,
};
pub use input::{Admission, ChildSteerStatus, Delivery, QueuedInput};
pub use live::{ClientInfo, ClientRef, LiveChild, LiveSession, NoSuchChild, resolve_child};
pub use provider::{
    KeyCheck, ModelDetail, ModelListSource, ProviderAuthStatus, ProviderInfo, RegisterAuthChoice,
};
pub use rb_schema::ipc::{
    AgentInfo, AgentRunStatus, ChildFileChange, CommandArgInfo, CommandComplete, CommandInfo,
    CommandKind, HistoryOp, HistoryRefusal, PermissionModeInfo, PipelineInfo, PipelineNodeInfo,
    RunChanges, RunInfo, TurnInfo, WorkspaceRootInfo, WorkspaceRootOrigin,
};
pub use rb_schema::ipc::{CommandOrigin, MentionPayload, NoticeLevel};
pub use rb_schema::ipc::{
    McpAction, McpPromptArgument, McpPromptInfo, McpResourceInfo, McpServerInfo, McpServerState,
    ServedToolStatus,
};
pub use request::{
    AskAction, ClientRequest, ImageInput, ImagePayload, SelectionOverride, SnapshotRestore,
};
pub use search::{SearchCursor, SearchHit};
pub use settings::{SettingChange, SettingChoice, SettingField, SettingSource};
pub use team::{
    RuntimeTeamInfo, RuntimeTeamMemberInfo, TeamMemberSpec, TeamMessageKindSpec,
    TeamMessageRecipient, TeamMessageView,
};
pub use wire::{ClientKind, ClientMessage, Hello, ServerMessage, Welcome};

pub use rb_schema::approval::{
    ApprovalChoice, ApprovalChoiceOption, ApprovalDecision, ApprovalScope, BatchApprovalItem,
    GrantBreadth, HeldToolInfo,
};
pub use rb_schema::event::RetryCause;
pub use rb_schema::job::{JobInfo, JobStatus};
pub use rb_schema::model::ReasoningEffort;
pub use rb_schema::session::{SessionInfo, SessionOrigin, SessionSummary};
pub use rb_schema::transcript::{
    CompactionTrigger, ContentBlock, MonitorStatus, ReasoningReplay, Role, TranscriptMessage,
};
pub use rb_schema::usage::{SubscriptionUsage, SubscriptionWindow, Usage};

/// The version of the socket protocol. A client says it in `Hello`, and a
/// daemon refuses a client of another version. A daemon reports it in
/// `Welcome` and `VersionInfo`.
///
/// 3 is the request and stream design of 2 with the stream's short lines
/// (event envelope 2): a client of 2 cannot read them, so the handshake and
/// a live handoff refuse the mix instead of leaving a client with no stream.
/// The docs call the design "protocol 2" where they contrast it with 1.
///
/// 4 sends the newest part of a transcript where 3 sent all of it
/// (`SessionOpened`, `AttachAccepted`, `Subscribed`, `SessionRewound` carry
/// `earlier`), and `LoadTranscript` pages the rest in.
pub const PROTOCOL_VERSION: u32 = 4;

/// The version of the event envelope, the `v` of every
/// [`stream::SessionEvent`] and [`stream::StreamHeader`]. Version 2 gave the
/// socket its short form (`stream::wire`) and made `ts` a number.
pub const EVENT_VERSION: u32 = 2;

#[cfg(test)]
mod golden_tests;

pub use rb_schema::diagrams::Diagrams;
