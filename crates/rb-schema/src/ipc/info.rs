//! Listing DTOs: workspace roots, permission modes, agents, pipelines,
//! runs and skills.

use crate::transcript::ImageRef;
use serde::{Deserialize, Serialize};

/// One directory of a session's workspace, for display.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceRootInfo {
    pub path: String,
    /// Whether the file tools may write here. Read-only roots come from
    /// approving a read outside the workspace.
    pub writable: bool,
    pub origin: WorkspaceRootOrigin,
}

/// Where a workspace directory comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceRootOrigin {
    /// The session's working directory.
    Cwd,
    /// Added to this session: a flag, a command, the config, or an approval.
    Added,
    /// Allowed for the project by a persisted approval, in every session.
    Project,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PermissionModeInfo {
    pub name: String,
    pub label: String,
    pub description: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AgentInfo {
    pub name: String,
    pub label: String,
    pub description: String,
    pub enabled: bool,
    /// The context a child of this agent starts from: `task` or `fork`.
    #[serde(default = "default_agent_context")]
    pub context: String,
}

/// The `context` of an agent whose record did not carry one.
fn default_agent_context() -> String {
    "task".to_string()
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PipelineInfo {
    pub name: String,
    pub label: String,
    pub description: Option<String>,
    pub nodes: Vec<PipelineNodeInfo>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PipelineNodeInfo {
    pub name: String,
    pub agent: String,
    pub waits_for: Vec<String>,
}

/// The terminal and live states of a child agent run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentRunStatus {
    Running,
    Succeeded,
    Failed,
    Cancelled,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RunInfo {
    pub run_id: String,
    pub parent_session_id: String,
    pub agent: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focus: Option<String>,
    pub status: AgentRunStatus,
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub background: bool,
    /// Unix seconds when this daemon admitted the run. Absent on older daemons.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<u64>,
    /// Monotonic elapsed time sampled by the daemon, frozen at completion.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elapsed_ms: Option<u64>,
    /// Reported child-session usage. Absent until a positive usage total
    /// arrives; the legacy usage event cannot distinguish missing from zero.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<crate::usage::Usage>,
    /// Latest context occupancy reported by this child, distinct from cumulative usage.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub last_context_tokens: u32,
    /// Effective child selection, including its own window and last request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<crate::model::ReasoningEffort>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_usage: Option<crate::usage::Usage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_cost: Option<f64>,
    /// Event-derived activity label, not model text or tool output.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activity: Option<String>,
    /// The child's provider and model, `provider/model`. Absent on older
    /// daemons.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// A short display label for the latest tool call or a small-tier
    /// summary of the recent activity. Never used as an instruction.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_action: Option<String>,
    /// A short name for addressing the child (`@alias`), unique among the
    /// parent's runs and stable for the run's life: lower case `[a-z0-9-]`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub alias: String,
    /// The object a schema child recorded through `submit_result`, as compact
    /// JSON clipped for display. Absent when the run asked for no schema or
    /// recorded nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<String>,
    /// How many generations the run sits below the session the roster was
    /// asked for: 0 for a child the session itself started. Absent on
    /// older daemons.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub depth: u32,
    /// `worktree` or `project_worktree` for an isolated copy of the
    /// workspace. Absent for a shared-workspace child and on older daemons.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub isolation: Option<String>,
    /// The run started as a fork of its parent's context. Absent on older
    /// daemons.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fork: bool,
    /// The spawn asked the child to record a result following a schema.
    /// Absent on older daemons.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub schema: bool,
    /// What an isolated child changed in its copy, as a summary: the
    /// counts, never the file list, because a `RunList` is broadcast and a
    /// changed-file list can hold thousands. `ListChildChanges` answers
    /// the list. Absent for a shared-workspace child.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changes: Option<RunChanges>,
}

fn is_zero(value: &u32) -> bool {
    *value == 0
}

/// The summary of an isolated child's workspace changes a `RunInfo` row
/// carries: the counts only. Whether anything was applied is the parent's
/// decision, so `applied` starts false and the daemon sets it when an
/// apply or a discard settles the changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunChanges {
    /// How many files the child changed in its copy.
    pub files: u32,
    /// Lines added over the changed files, where they were counted.
    pub added: u64,
    /// Lines removed over the changed files, where they were counted.
    pub removed: u64,
    /// Whether the parent already applied the changes, or discarded the
    /// copy they sit in.
    #[serde(default)]
    pub applied: bool,
}

/// One file of an isolated child's changes, as `ListChildChanges` lists
/// it. `added` and `removed` are the line counts, `None` where the file is
/// binary.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChildFileChange {
    pub path: String,
    /// `added`, `modified` or `removed`.
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub added: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub removed: Option<u64>,
}

/// Where a command comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandKind {
    /// The daemon's own (`compact`).
    Builtin,
    /// A user-invocable skill.
    Skill,
    /// A prompt an MCP server offers, named `<server>:<prompt>`.
    Mcp,
    /// Registered by a plugin or the user's files, in Lua or as a
    /// Markdown prompt file.
    Plugin,
}

/// Where the values of a command argument come from.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandComplete {
    /// A fixed list.
    Values(Vec<String>),
    /// A source the client knows by name: `files`, `agents`, `skills`,
    /// `models`.
    Source(String),
}

/// One declared argument of a command.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandArgInfo {
    pub name: String,
    #[serde(default)]
    pub required: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub complete: Option<CommandComplete>,
}

/// A command the session offers, as `ListCommands` lists it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandInfo {
    /// What `RunCommand` takes: `compact`, `review`, `<plugin>:<name>`,
    /// `<server>:<prompt>`.
    pub name: String,
    /// The name without its plugin, when it runs a command of a plugin and
    /// no other command answers to it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub short: Option<String>,
    pub description: String,
    pub kind: CommandKind,
    /// Who registered it: `core`, `user`, `project`, `plugin:<name>`,
    /// `mcp:<server>`.
    pub owner: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<CommandArgInfo>,
    /// A freeform hint for the arguments, such as `[issue] [priority]`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arg_hint: Option<String>,
    /// Other names the command answers to.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<String>,
    /// Left out of palettes and completion. It still runs.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hidden: bool,
}

/// One user turn of a session, a place a rewind or a fork can cut at.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnInfo {
    /// The turn's user message. A rewind or fork names the turn by this id.
    pub message_id: String,
    /// Position among the session's turns, from 1.
    pub index: usize,
    pub created_at: u64,
    /// The first line of what the user wrote, cut to fit one row.
    pub preview: String,
    /// What the user wrote, for putting back in the input box. A skill turn
    /// reads `/name args`.
    pub prompt: String,
    /// The pictures of the message, under the chips `prompt` names them by.
    /// A client that puts the prompt back sends them again as
    /// `ImageInput::Stored`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<ImageRef>,
    /// Messages from this turn on, which a rewind to it removes.
    pub removed_messages: usize,
    /// Files of the workspace that changed after this turn started: what a
    /// rewind that restores code would write back or remove. Zero when the
    /// session's workspace has no file snapshots.
    #[serde(default)]
    pub files_changed: u32,
    /// A short sample of paths changed between the turn and the latest
    /// workspace snapshot. None when no snapshot pair was available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_paths: Option<Vec<String>>,
}

/// What a request to change a session's history asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HistoryOp {
    Rewind,
    Fork,
    /// Put the workspace files back the way they were right before the
    /// last code restore (`/redo`). The transcript is not touched.
    Redo,
}

/// Why the daemon would not rewind, fork or redo a restore.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HistoryRefusal {
    /// A turn is running in the session. Cancel it and wait for `TurnReady`.
    TurnRunning,
    /// The session waits for an answer to a tool approval.
    ApprovalPending,
    /// A monitor, a background job, a child agent or a team still runs for
    /// the session (or for another session in the same workspace, when a
    /// code restore is asked for), and a rewind would leave it reporting
    /// into a conversation that no longer holds what started it.
    WorkRunning,
    /// The session changed since the client listed its turns. List again.
    StaleRevision,
    /// The message is not a user turn of the session.
    UnknownTurn,
    /// Another client owns the session's input.
    NotOwner,
    /// A rewind needs the session open in the daemon.
    NotOpen,
    /// The new session could not be populated from the source.
    CopyFailed,
}
