//! Hook events: what a hook is told and what it may answer.
//!
//! One set of types serves every kind of hook. A Rust host implements
//! `rb_agent::hooks::Hooks` with them, a Lua handler sees each context as a
//! table, and a command hook reads it as JSON on stdin. The field names are
//! the ones `lua-api.md` section 3.3 lists, so the three agree.

use crate::session::{SessionOrigin, WorkspaceRoot};
use crate::transcript::{CompactionTrigger, TranscriptMessage};
pub use crate::transcript::{NoteLifetime, OnCompact};
use crate::usage::Usage;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

/// A point in a session where hooks run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HookEvent {
    SessionStart,
    SessionEnd,
    PromptSubmit,
    TurnStart,
    TurnStep,
    ToolCheck,
    ToolCall,
    ToolResult,
    AgentSpawn,
    AgentFinish,
    ApprovalRequested,
    ApprovalResolved,
    TurnComplete,
    CompactBefore,
    CompactAfter,
    ModeChanged,
    ModelChanged,
    RootsChanged,
    MessageAdded,
    UsageUpdated,
    TurnError,
    ContextInject,
}

impl HookEvent {
    pub const ALL: [HookEvent; 22] = [
        Self::SessionStart,
        Self::SessionEnd,
        Self::PromptSubmit,
        Self::TurnStart,
        Self::TurnStep,
        Self::ToolCheck,
        Self::ToolCall,
        Self::ToolResult,
        Self::AgentSpawn,
        Self::AgentFinish,
        Self::ApprovalRequested,
        Self::ApprovalResolved,
        Self::TurnComplete,
        Self::CompactBefore,
        Self::CompactAfter,
        Self::ModeChanged,
        Self::ModelChanged,
        Self::RootsChanged,
        Self::MessageAdded,
        Self::UsageUpdated,
        Self::TurnError,
        Self::ContextInject,
    ];

    /// The name a script registers with and a context carries as `event`.
    pub fn name(self) -> &'static str {
        match self {
            Self::SessionStart => "session.start",
            Self::SessionEnd => "session.end",
            Self::PromptSubmit => "prompt.submit",
            Self::TurnStart => "turn.start",
            Self::TurnStep => "turn.step",
            Self::ToolCheck => "tool.check",
            Self::ToolCall => "tool.call",
            Self::ToolResult => "tool.result",
            Self::AgentSpawn => "agent.spawn",
            Self::AgentFinish => "agent.finish",
            Self::ApprovalRequested => "approval.requested",
            Self::ApprovalResolved => "approval.resolved",
            Self::TurnComplete => "turn.complete",
            Self::CompactBefore => "compact.before",
            Self::CompactAfter => "compact.after",
            Self::ModeChanged => "mode.changed",
            Self::ModelChanged => "model.changed",
            Self::RootsChanged => "roots.changed",
            Self::MessageAdded => "message.added",
            Self::UsageUpdated => "usage.updated",
            Self::TurnError => "turn.error",
            Self::ContextInject => "context.inject",
        }
    }

    /// The event a name stands for.
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|event| event.name() == name)
    }

    /// Whether the turn waits for the handlers and uses what they return.
    /// Passive events run off the turn path and ignore returns.
    pub fn is_active(self) -> bool {
        matches!(
            self,
            Self::PromptSubmit
                | Self::ToolCheck
                | Self::ToolCall
                | Self::ToolResult
                | Self::AgentSpawn
                | Self::ApprovalRequested
                | Self::TurnComplete
                | Self::CompactBefore
                | Self::ContextInject
        )
    }
}

/// What caused a user turn.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnOrigin {
    Tui,
    Headless,
    Command,
    #[default]
    Client,
    Wake,
    /// A fresh turn continuing the session's active goal.
    Goal,
    /// A child agent's own turn.
    Child,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionSource {
    Open,
    Resume,
    Fork,
    Reload,
    Child,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionEndReason {
    Close,
    Shutdown,
    ChildDone,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionStartCtx {
    pub session_id: String,
    pub cwd: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_root: Option<String>,
    pub provider: String,
    pub model: String,
    pub mode: String,
    /// `None` at top level.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_session_id: Option<String>,
    pub source: SessionSource,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionEndCtx {
    pub session_id: String,
    pub reason: SessionEndReason,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptSubmitCtx {
    pub session_id: String,
    pub text: String,
    /// Paths the prompt mentions with `@`.
    #[serde(default)]
    pub mentions: Vec<String>,
    pub origin: TurnOrigin,
}

/// What a `prompt.submit` hook decides.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum PromptSubmitResult {
    #[default]
    Pass,
    /// The input is refused and not stored. The reason is shown to the user.
    Block { reason: String },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnStartCtx {
    pub session_id: String,
    pub turn_id: String,
    pub origin: TurnOrigin,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCallRef {
    pub id: String,
    pub name: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TurnStepCtx {
    pub session_id: String,
    pub turn_id: String,
    /// The model's answers so far in this user turn, this one included.
    pub step: u32,
    pub stop_reason: String,
    pub usage: Usage,
    pub tool_calls: Vec<ToolCallRef>,
}

/// A path a tool call touches.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolResource {
    /// Always `"path"`: the only kind a hook sees.
    pub kind: String,
    pub path: String,
    /// `"read"` or `"write"`.
    pub access: String,
}

/// The shell command of a call to a shell-like tool.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCommand {
    pub raw: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub program: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    /// More than one command, or anything a plain argument list cannot say.
    pub compound: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpRef {
    pub server: String,
    pub tool: String,
}

/// The tool call every tool hook sees.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolCallCtx {
    pub session_id: String,
    pub turn_id: String,
    /// The model-visible tool name.
    pub tool: String,
    pub tool_use_id: String,
    pub input: Value,
    pub cwd: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    pub mode: String,
    /// `"read"`, `"write"`, `"execute"`, `"network"` or `"other"`.
    pub category: String,
    #[serde(default)]
    pub resources: Vec<ToolResource>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<ToolCommand>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp: Option<McpRef>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GateLabel {
    Allow,
    Ask,
    Deny,
}

/// A `tool.check` context: the call and what the permission engine decided.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolCheckCtx {
    #[serde(flatten)]
    pub call: ToolCallCtx,
    pub decision: GateLabel,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The first rule that decided, when the engine named one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rule: Option<String>,
}

/// What a `tool.check` hook decides. It can tighten the decision and never
/// loosen it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum ToolCheckVerdict {
    #[default]
    Keep,
    Ask {
        reason: String,
    },
    Deny {
        reason: String,
    },
}

impl ToolCheckVerdict {
    fn rank(&self) -> u8 {
        match self {
            Self::Keep => 0,
            Self::Ask { .. } => 1,
            Self::Deny { .. } => 2,
        }
    }

    /// The stricter of two verdicts. The earlier one wins a tie.
    pub fn stricter(self, other: Self) -> Self {
        if other.rank() > self.rank() {
            other
        } else {
            self
        }
    }
}

/// A `tool.call` context: the call, after the gate allowed it or the user
/// approved it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolRunCtx {
    #[serde(flatten)]
    pub call: ToolCallCtx,
    /// The call passed an approval.
    pub approved: bool,
}

/// What a `tool.call` hook decides.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum ToolVerdict {
    #[default]
    Proceed,
    /// The call does not run. The reason is its result.
    Deny { reason: String },
    /// The call runs with this input, after the gate judges it again.
    Rewrite { input: Value },
    /// The call does not run. This is its result.
    Replace { output: String, is_error: bool },
}

/// A `tool.result` context: the call and its outcome, after the output cap.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolResultCtx {
    #[serde(flatten)]
    pub call: ToolCallCtx,
    pub output: String,
    pub is_error: bool,
    pub duration_ms: u64,
    /// The output cap cut the output and spilled the full text to a file.
    pub truncated: bool,
    /// The owners of the hooks that patched this result so far.
    #[serde(default)]
    pub modified_by: Vec<String>,
}

/// One change a hook made to a tool call or its result, and whose it was.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PatchMark {
    /// The hook's id.
    pub owner: String,
    pub change: PatchChange,
}

/// What `tool.result` hooks change. `Default` changes nothing.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ToolResultPatch {
    /// Replaces the output.
    pub output: Option<String>,
    /// Added after the output.
    pub append: Option<String>,
    pub is_error: Option<bool>,
    /// Shown to the user and never sent to the model.
    pub annotation: Option<String>,
    /// The hooks that patched, in order.
    pub owners: Vec<String>,
    /// What each hook changed of what the model reads, in order. A bus of
    /// hooks fills it in; a single hook leaves it empty.
    pub marks: Vec<PatchMark>,
}

impl ToolResultPatch {
    pub fn is_empty(&self) -> bool {
        self.output.is_none()
            && self.append.is_none()
            && self.is_error.is_none()
            && self.annotation.is_none()
    }

    /// The output and error flag a result has once this patch is applied.
    pub fn apply(&self, output: &str, is_error: bool) -> (String, bool) {
        let mut text = self.output.clone().unwrap_or_else(|| output.to_string());
        if let Some(extra) = &self.append {
            if !text.is_empty() && !text.ends_with('\n') {
                text.push('\n');
            }
            text.push_str(extra);
        }
        (text, self.is_error.unwrap_or(is_error))
    }

    /// Fold a later patch into this one. A later `output` or `is_error`
    /// replaces an earlier one and an `append` goes after the earlier
    /// appends. Annotations join with a blank line.
    pub fn chain(&mut self, later: ToolResultPatch) {
        if later.output.is_some() {
            self.output = later.output;
            // An append made before a replacement belongs to the old text.
            self.append = None;
        }
        if let Some(text) = later.append {
            match &mut self.append {
                Some(existing) => {
                    existing.push('\n');
                    existing.push_str(&text);
                }
                None => self.append = Some(text),
            }
        }
        if later.is_error.is_some() {
            self.is_error = later.is_error;
        }
        if let Some(note) = later.annotation {
            match &mut self.annotation {
                Some(existing) => {
                    existing.push_str("\n\n");
                    existing.push_str(&note);
                }
                None => self.annotation = Some(note),
            }
        }
        self.owners.extend(later.owners);
        self.marks.extend(later.marks);
    }
}

/// An `agent.spawn` context: a child is about to start.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpawnCtx {
    /// The parent's session.
    pub session_id: String,
    pub agent: String,
    pub task: String,
    pub cwd: String,
    pub provider: String,
    pub model: String,
    pub mode: String,
    pub backend: String,
    pub depth: u32,
    pub child_session_id: String,
    /// The context the child starts from: `task` (the spawn's task alone)
    /// or `fork` (the parent's messages up to this spawn call).
    #[serde(default = "default_spawn_context")]
    pub context: String,
    /// The child's workspace: shared, a private snapshot (`worktree`),
    /// or a real Git branch (`project_worktree`). The `cwd` names the checkout.
    #[serde(default = "default_spawn_isolation")]
    pub isolation: String,
}

/// The `context` of a spawn whose record did not carry one.
fn default_spawn_context() -> String {
    "task".to_string()
}

/// The `isolation` of a spawn whose record did not carry one.
fn default_spawn_isolation() -> String {
    "shared".to_string()
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum SpawnVerdict {
    #[default]
    Proceed,
    Deny {
        reason: String,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentStatus {
    Ok,
    Error,
    Cancelled,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AgentFinishCtx {
    /// The parent's session.
    pub session_id: String,
    pub agent: String,
    pub child_session_id: String,
    pub status: AgentStatus,
    /// The first 8 KiB of the child's answer.
    pub text: String,
    /// The object the child recorded through `submit_result`, when the spawn
    /// asked for a schema and the child handed one in.
    #[serde(default)]
    pub result: Option<Value>,
    /// The files a `worktree` child changed in its copy, when its run could
    /// read them: `{ workspace, files, applied }`, `applied` always false
    /// here (applying is a later, separate step).
    #[serde(default)]
    pub changes: Option<Value>,
    pub usage: Usage,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ApprovalItemCtx {
    pub tool_use_id: String,
    pub tool: String,
    pub input: Value,
    pub reason: String,
    pub category: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ApprovalRequestCtx {
    pub session_id: String,
    pub items: Vec<ApprovalItemCtx>,
}

/// What an `approval.requested` hook decides. A hook can refuse the request
/// and cannot grant it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum ApprovalVerdict {
    #[default]
    Pass,
    Deny {
        reason: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalResolvedItem {
    pub tool_use_id: String,
    /// `"approved"` or `"denied"`.
    pub decision: String,
    /// `"once"`, `"session"` or `"project"`.
    pub scope: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalResolvedCtx {
    pub session_id: String,
    pub items: Vec<ApprovalResolvedItem>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HookError {
    pub code: String,
    pub message: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnEndCtx {
    pub session_id: String,
    pub turn_id: String,
    /// `end_turn`, `max_tokens`, `cancelled`, `max_turns`,
    /// `approval_needed`, `denied` or `error`.
    pub stop_reason: String,
    pub origin: TurnOrigin,
    /// How many times a hook has already kept this user turn going.
    pub continuations: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<HookError>,
    pub cwd: String,
}

/// What a `turn.complete` hook decides.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum TurnEndDirective {
    #[default]
    None,
    /// The turn goes on: this text reaches the model as a note of kind
    /// `continue` and the model answers it.
    Continue { text: String },
    /// As above, but yield to any waiting user input.
    ContinueIfIdle { text: String },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompactCtx {
    pub session_id: String,
    pub trigger: CompactionTrigger,
    pub context_tokens: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focus: Option<String>,
}

/// What `compact.before` hooks decide.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum CompactDirective {
    #[default]
    Default,
    /// No compaction now. Not honored when the provider already refused the
    /// request for its length.
    Skip { reason: String },
    /// Added to the summarizer's instructions.
    Instructions(String),
    /// The summary, written without calling the summarizer.
    Summary(String),
}

impl CompactDirective {
    fn rank(&self) -> u8 {
        match self {
            Self::Default => 0,
            Self::Instructions(_) => 1,
            Self::Summary(_) => 2,
            Self::Skip { .. } => 3,
        }
    }

    /// Fold a later hook's directive into this one: a skip beats a summary,
    /// a summary beats instructions, the first summary wins, and
    /// instructions join in order.
    pub fn merge(self, later: Self) -> Self {
        match (self, later) {
            (Self::Instructions(a), Self::Instructions(b)) => {
                Self::Instructions(format!("{a}\n\n{b}"))
            }
            (earlier, later) => {
                if later.rank() > earlier.rank() {
                    later
                } else {
                    earlier
                }
            }
        }
    }
}

/// What one `compact.before` hook answers: the directive, and what it asks
/// to keep with the boundary.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CompactReply {
    pub directive: CompactDirective,
    /// Stored on the `Compaction` block under these keys and handed to
    /// `compact.after`. Ignored when the directive skips the compaction.
    pub preserve: BTreeMap<String, serde_json::Value>,
}

impl CompactReply {
    /// A reply with a directive and nothing to preserve.
    pub fn of(directive: CompactDirective) -> Self {
        Self {
            directive,
            preserve: BTreeMap::new(),
        }
    }

    /// Fold a later hook's reply into this one. Directives merge as
    /// [`CompactDirective::merge`] says. A key two hooks both set keeps the
    /// first one's value, as the first summary wins.
    pub fn merge(mut self, later: Self) -> Self {
        for (key, value) in later.preserve {
            self.preserve.entry(key).or_insert(value);
        }
        self.directive = self.directive.merge(later.directive);
        self
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompactAfterCtx {
    pub session_id: String,
    pub trigger: CompactionTrigger,
    pub summary_message_index: usize,
    pub tokens_before: u32,
    pub tokens_after: u32,
    /// What the `compact.before` hooks asked to keep, as stored on the
    /// boundary.
    #[serde(default)]
    pub preserve: BTreeMap<String, serde_json::Value>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModeChangeBy {
    User,
    Command,
    AgentDefinition,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModeChangedCtx {
    pub session_id: String,
    pub from: String,
    pub to: String,
    pub by: ModeChangeBy,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelRef {
    pub provider: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelChangedCtx {
    pub session_id: String,
    pub from: ModelRef,
    pub to: ModelRef,
    pub by: ModeChangeBy,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RootsChangedCtx {
    pub session_id: String,
    pub cwd: String,
    pub roots: Vec<String>,
    pub added: Vec<String>,
    pub removed: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MessageAddedCtx {
    pub session_id: String,
    pub index: usize,
    pub message: TranscriptMessage,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct UsageUpdatedCtx {
    pub session_id: String,
    pub turn: Usage,
    pub session_total: Usage,
    pub context_tokens: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnErrorCtx {
    pub session_id: String,
    pub turn_id: String,
    pub code: String,
    pub message: String,
    /// The request is sent again.
    pub retryable: bool,
    pub attempt: u32,
}

/// What a producer hands the injection seam: one note for the model. The
/// harness adds who produced it, so a producer cannot speak for another.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoteSpec {
    /// The producer's own name for the note, `[a-z0-9_.-]{1,64}`. The
    /// harness puts the producer in front of it: `<producer>.<key>`.
    pub key: String,
    /// `[a-z0-9_.-]{1,64}`. The key when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    pub text: String,
    /// A `tool_use_id` of the batch that just ran, when the note is about
    /// that call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attach: Option<String>,
    #[serde(default)]
    pub lifetime: NoteLifetime,
    #[serde(default)]
    pub on_compact: OnCompact,
    /// Higher goes first within one delivery.
    #[serde(default)]
    pub priority: i32,
    /// The text quotes something the producer does not vouch for. It is
    /// scanned for text shaped like instructions and marked when it has
    /// any.
    #[serde(default)]
    pub untrusted: bool,
}

impl NoteSpec {
    /// A kept note `key` with `text` and every other field at its default.
    pub fn new(key: impl Into<String>, text: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            kind: None,
            text: text.into(),
            attach: None,
            lifetime: NoteLifetime::Kept,
            on_compact: OnCompact::Drop,
            priority: 0,
            untrusted: false,
        }
    }

    /// This note with `kind`.
    pub fn kind(mut self, kind: impl Into<String>) -> Self {
        self.kind = Some(kind.into());
        self
    }

    /// This note with `on_compact`.
    pub fn on_compact(mut self, on_compact: OnCompact) -> Self {
        self.on_compact = on_compact;
        self
    }

    /// This note, marked as quoting text the producer does not vouch for.
    pub fn untrusted(mut self) -> Self {
        self.untrusted = true;
        self
    }
}

/// A note with its producer, as the harness built it from a [`NoteSpec`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Note {
    /// `core`, `host`, `plugin:<name>`, `client:<name>`, `user` or
    /// `project`.
    pub source: String,
    /// `<producer>.<spec.key>`, where the producer is the source with its
    /// `plugin:` prefix left off.
    pub key: String,
    pub spec: NoteSpec,
}

impl Note {
    /// The note `spec` from `source`, with the key the source may write
    /// under.
    pub fn from_source(source: &str, spec: NoteSpec) -> Self {
        let producer = source.strip_prefix("plugin:").unwrap_or(source);
        Self {
            source: source.to_string(),
            key: format!("{producer}.{}", spec.key),
            spec,
        }
    }

    /// A note the harness itself produced.
    pub fn core(spec: NoteSpec) -> Self {
        Self::from_source("core", spec)
    }

    /// What it is about: its kind, or its key.
    pub fn kind(&self) -> &str {
        self.spec.kind.as_deref().unwrap_or(&self.spec.key)
    }
}

/// What a hook changed about a tool call.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PatchChange {
    /// `tool.call` rewrote the input.
    Input,
    /// `tool.call` supplied the result, so the tool did not run.
    Result,
    /// `tool.result` replaced the output.
    Output,
    /// `tool.result` added text after the output.
    Append,
    /// `tool.result` changed whether the result is an error.
    IsError,
}

/// How text a client sends with `Inject` reaches the model.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Framing {
    /// As a note, marked as text from the harness.
    #[default]
    Reminder,
    /// As the user's own message. Only the session's owner may send it.
    User,
}

/// Why the notes are being collected.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InjectReason {
    /// The first request of a user turn.
    TurnStart,
    /// A request after a batch of tool calls.
    AfterTools,
    /// The first request after a `turn.complete` hook kept the turn going.
    Continue,
    /// The first request of a turn the harness started on its own.
    Wake,
    /// The first request of an idle goal turn.
    Goal,
    /// The first request after a compaction.
    Compact,
    /// The first request of a session loaded from disk.
    Resume,
}

/// A call of the batch that just ran, as `context.inject` sees it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolOutcomeInfo {
    pub tool_use_id: String,
    pub name: String,
    pub is_error: bool,
    /// The files the call named.
    #[serde(default)]
    pub paths: Vec<String>,
}

/// A `context.inject` context: the request about to go out.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct InjectCtx {
    pub session_id: String,
    pub turn_id: String,
    /// The model's answers so far in this user turn.
    pub step: u32,
    pub reason: InjectReason,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    pub mode: String,
    pub provider: String,
    pub model: String,
    pub cwd: String,
    /// The local date, `YYYY-MM-DD`.
    pub date: String,
    /// The session's usage so far.
    pub usage: Usage,
    pub context_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    /// The calls of the batch that just ran. Empty when none did.
    #[serde(default)]
    pub last_batch: Vec<ToolOutcomeInfo>,
    /// The user turns of the session, this one included.
    pub turns_since_start: u32,
    /// The directories besides `cwd` the file tools may use.
    #[serde(default)]
    pub roots: Vec<WorkspaceRoot>,
}

/// A point in the daemon's life where the daemon VM's handlers run
/// (`lua-api.md` 3.4). Every one is passive: a handler's answer is ignored
/// and nothing waits for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DaemonEvent {
    DaemonStart,
    DaemonStop,
    SessionOpened,
    SessionClosed,
    SessionDeleted,
    ApprovalPending,
    TurnFinished,
    ClientAttached,
    ClientDetached,
    PluginUnload,
}

impl DaemonEvent {
    pub const ALL: [DaemonEvent; 10] = [
        Self::DaemonStart,
        Self::DaemonStop,
        Self::SessionOpened,
        Self::SessionClosed,
        Self::SessionDeleted,
        Self::ApprovalPending,
        Self::TurnFinished,
        Self::ClientAttached,
        Self::ClientDetached,
        Self::PluginUnload,
    ];

    /// The name a script registers with and a context carries as `event`.
    pub fn name(self) -> &'static str {
        match self {
            Self::DaemonStart => "daemon.start",
            Self::DaemonStop => "daemon.stop",
            Self::SessionOpened => "session.opened",
            Self::SessionClosed => "session.closed",
            Self::SessionDeleted => "session.deleted",
            Self::ApprovalPending => "approval.pending",
            Self::TurnFinished => "turn.finished",
            Self::ClientAttached => "client.attached",
            Self::ClientDetached => "client.detached",
            Self::PluginUnload => "plugin.unload",
        }
    }

    /// The event a name stands for.
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|event| event.name() == name)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonStartCtx {
    pub version: String,
    pub data_dir: String,
}

/// Why the daemon VM that gets `daemon.stop` or `plugin.unload` goes away.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DaemonStopReason {
    /// The daemon is shutting down.
    Shutdown,
    /// `ReloadDaemonScripts` built a new VM that takes this one's place.
    Reload,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonStopCtx {
    pub reason: DaemonStopReason,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionOpenedCtx {
    pub session_id: String,
    pub cwd: String,
    pub origin: SessionOrigin,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionClosedCtx {
    pub session_id: String,
}

/// Why a session was deleted.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionDeleteReason {
    /// A client asked: `DeleteSession`, `rustbucket sessions rm`.
    User,
    /// The daemon removed it as old.
    Prune,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionDeletedCtx {
    pub session_id: String,
    pub reason: SessionDeleteReason,
}

/// Calls of a session now wait for an answer. `clients` is how many
/// interactive clients are attached to give it: a handler that notifies the
/// user elsewhere does so when it is zero.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ApprovalPendingCtx {
    pub session_id: String,
    pub items: Vec<ApprovalItemCtx>,
    pub clients: u32,
}

/// A turn is over. `stop_reason` is `end_turn` or `cancelled`, or the failure
/// kind of a turn that failed (`max_turns`, `provider_error`, ...).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnFinishedCtx {
    pub session_id: String,
    pub turn_id: String,
    pub stop_reason: String,
    pub duration_ms: u64,
    pub origin: TurnOrigin,
    pub clients: u32,
}

/// A client of a live session, as `client.attached` and `client.detached`
/// carry it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientRecord {
    /// The daemon's id for the attachment.
    pub id: u64,
    /// `tui`, `headless` or `client`.
    pub kind: String,
    /// The name the client gave in its `Hello`.
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance: Option<String>,
    /// Unix seconds when it attached.
    pub attached_at: u64,
    pub owns_input: bool,
    /// The child session it views, if it views one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focus: Option<String>,
}

/// A client attached to a live top-level session (`client.attached`), or
/// left it (`client.detached`). The record is the client as it was.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientCtx {
    pub session_id: String,
    pub client: ClientRecord,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginUnloadCtx {
    pub reason: DaemonStopReason,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn every_event_name_parses_back() {
        for event in HookEvent::ALL {
            assert_eq!(HookEvent::from_name(event.name()), Some(event));
        }
        assert_eq!(HookEvent::from_name("bogus"), None);
    }

    fn call() -> ToolCallCtx {
        ToolCallCtx {
            session_id: "s1".into(),
            turn_id: "t1".into(),
            tool: "shell".into(),
            tool_use_id: "call_1".into(),
            input: json!({"command": "ls -la"}),
            cwd: "/work".into(),
            agent: None,
            mode: "regular".into(),
            category: "execute".into(),
            resources: vec![],
            command: Some(ToolCommand {
                raw: "ls -la".into(),
                program: Some("ls".into()),
                args: vec!["-la".into()],
                compound: false,
            }),
            mcp: None,
        }
    }

    /// A command hook reads this on stdin, so the shape is a contract.
    #[test]
    fn a_tool_call_context_is_flat_json() {
        let ctx = ToolRunCtx {
            call: call(),
            approved: true,
        };
        assert_eq!(
            serde_json::to_value(&ctx).unwrap(),
            json!({
                "session_id": "s1",
                "turn_id": "t1",
                "tool": "shell",
                "tool_use_id": "call_1",
                "input": {"command": "ls -la"},
                "cwd": "/work",
                "mode": "regular",
                "category": "execute",
                "resources": [],
                "command": {"raw": "ls -la", "program": "ls", "args": ["-la"], "compound": false},
                "approved": true
            })
        );
    }

    #[test]
    fn a_check_context_carries_the_decision() {
        let ctx = ToolCheckCtx {
            call: call(),
            decision: GateLabel::Ask,
            reason: Some("shell asks".into()),
            rule: None,
        };
        let value = serde_json::to_value(&ctx).unwrap();
        assert_eq!(value["decision"], "ask");
        assert_eq!(value["reason"], "shell asks");
        assert_eq!(value["tool"], "shell");
        assert!(value.get("rule").is_none());
    }

    #[test]
    fn a_turn_end_context_names_its_origin_and_error() {
        let ctx = TurnEndCtx {
            session_id: "s1".into(),
            turn_id: "t1".into(),
            stop_reason: "error".into(),
            origin: TurnOrigin::Headless,
            continuations: 0,
            error: Some(HookError {
                code: "provider".into(),
                message: "boom".into(),
            }),
            cwd: "/work".into(),
        };
        assert_eq!(
            serde_json::to_value(&ctx).unwrap(),
            json!({
                "session_id": "s1",
                "turn_id": "t1",
                "stop_reason": "error",
                "origin": "headless",
                "continuations": 0,
                "error": {"code": "provider", "message": "boom"},
                "cwd": "/work"
            })
        );
    }

    #[test]
    fn every_daemon_event_name_reads_back() {
        for event in DaemonEvent::ALL {
            assert_eq!(DaemonEvent::from_name(event.name()), Some(event));
        }
        let names: std::collections::BTreeSet<_> =
            DaemonEvent::ALL.iter().map(|e| e.name()).collect();
        assert_eq!(names.len(), DaemonEvent::ALL.len());
        // A session event is not a daemon event, and the other way round.
        assert_eq!(DaemonEvent::from_name("turn.complete"), None);
        assert_eq!(HookEvent::from_name("turn.finished"), None);
    }

    #[test]
    fn the_daemon_event_contexts_use_the_documented_fields() {
        assert_eq!(
            serde_json::to_value(TurnFinishedCtx {
                session_id: "s1".into(),
                turn_id: "t1".into(),
                stop_reason: "end_turn".into(),
                duration_ms: 1200,
                origin: TurnOrigin::Headless,
                clients: 0,
            })
            .unwrap(),
            json!({
                "session_id": "s1", "turn_id": "t1", "stop_reason": "end_turn",
                "duration_ms": 1200, "origin": "headless", "clients": 0
            })
        );
        assert_eq!(
            serde_json::to_value(SessionOpenedCtx {
                session_id: "s1".into(),
                cwd: "/work".into(),
                origin: SessionOrigin::Tui,
            })
            .unwrap(),
            json!({ "session_id": "s1", "cwd": "/work", "origin": "tui" })
        );
        assert_eq!(
            serde_json::to_value(SessionDeletedCtx {
                session_id: "s1".into(),
                reason: SessionDeleteReason::User,
            })
            .unwrap(),
            json!({ "session_id": "s1", "reason": "user" })
        );
        assert_eq!(
            serde_json::to_value(DaemonStopCtx {
                reason: DaemonStopReason::Reload
            })
            .unwrap(),
            json!({ "reason": "reload" })
        );
    }

    #[test]
    fn a_session_start_context_leaves_out_what_is_unset() {
        let ctx = SessionStartCtx {
            session_id: "s1".into(),
            cwd: "/work".into(),
            project_root: None,
            provider: "p".into(),
            model: "m".into(),
            mode: "regular".into(),
            agent: None,
            parent_session_id: None,
            source: SessionSource::Resume,
        };
        assert_eq!(
            serde_json::to_value(&ctx).unwrap(),
            json!({
                "session_id": "s1", "cwd": "/work", "provider": "p",
                "model": "m", "mode": "regular", "source": "resume"
            })
        );
    }

    #[test]
    fn the_stricter_check_verdict_wins() {
        let ask = ToolCheckVerdict::Ask { reason: "a".into() };
        let deny = ToolCheckVerdict::Deny { reason: "d".into() };
        assert_eq!(ToolCheckVerdict::Keep.stricter(ask.clone()), ask);
        assert_eq!(ask.clone().stricter(deny.clone()), deny);
        assert_eq!(deny.clone().stricter(ask), deny);
        assert_eq!(
            ToolCheckVerdict::Deny { reason: "1".into() }
                .stricter(ToolCheckVerdict::Deny { reason: "2".into() }),
            ToolCheckVerdict::Deny { reason: "1".into() }
        );
    }

    #[test]
    fn result_patches_chain_in_order() {
        let mut patch = ToolResultPatch::default();
        patch.chain(ToolResultPatch {
            append: Some("one".into()),
            owners: vec!["a".into()],
            ..ToolResultPatch::default()
        });
        patch.chain(ToolResultPatch {
            append: Some("two".into()),
            is_error: Some(true),
            owners: vec!["b".into()],
            ..ToolResultPatch::default()
        });
        assert_eq!(patch.append.as_deref(), Some("one\ntwo"));
        assert_eq!(patch.is_error, Some(true));
        assert_eq!(patch.owners, ["a", "b"]);
        // A replacement drops the appends made to the text it replaces.
        patch.chain(ToolResultPatch {
            output: Some("new".into()),
            ..ToolResultPatch::default()
        });
        assert_eq!(patch.output.as_deref(), Some("new"));
        assert_eq!(patch.append, None);
    }

    #[test]
    fn compact_directives_merge_by_strength() {
        use CompactDirective as D;
        let skip = D::Skip {
            reason: "no".into(),
        };
        assert_eq!(
            D::Instructions("a".into()).merge(D::Instructions("b".into())),
            D::Instructions("a\n\nb".into())
        );
        assert_eq!(
            D::Instructions("a".into()).merge(D::Summary("s".into())),
            D::Summary("s".into())
        );
        assert_eq!(
            D::Summary("first".into()).merge(D::Summary("second".into())),
            D::Summary("first".into())
        );
        assert_eq!(D::Summary("s".into()).merge(skip.clone()), skip);
        assert_eq!(skip.clone().merge(D::Instructions("a".into())), skip);
        assert_eq!(D::Default.merge(D::Default), D::Default);
    }
}
