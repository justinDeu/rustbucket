//! What the daemon sends a client.

use crate::input::{Admission, Delivery, QueuedInput};
use crate::live::{ClientInfo, ClientRef, LiveSession};
use crate::provider::{ModelDetail, ModelListSource, ProviderInfo};
use crate::request::ImagePayload;
use crate::team::{RuntimeTeamInfo, RuntimeTeamMemberInfo, TeamMessageView};
use rb_schema::approval::{BatchApprovalItem, HeldToolInfo};
use rb_schema::event::{RetryCause, TurnEvent};
use rb_schema::hook::PatchChange;
use rb_schema::ipc::{
    AgentInfo, CommandInfo, HistoryOp, HistoryRefusal, PermissionModeInfo, PipelineInfo, RunInfo,
    TurnInfo, WorkspaceRootInfo,
};
use rb_schema::ipc::{McpResourceInfo, McpServerInfo, NoticeLevel, ServedToolStatus};
use rb_schema::job::JobInfo;
use rb_schema::model::ReasoningEffort;
use rb_schema::plugin::PluginInfo;
use rb_schema::question::Question;
use rb_schema::session::SessionSummary;
use rb_schema::status::{ContextBreakdown, StatusSnapshot};
use rb_schema::tool::ToolDescriptor;
use rb_schema::transcript::{CompactionTrigger, NoteLifetime, TranscriptMessage};
use rb_schema::usage::{ModelUsage, ResponseSpend, SubscriptionUsage, Usage};
use serde::{Deserialize, Serialize};

/// The `Error` the daemon answers a request that would start a turn while
/// another turn of the session runs: a client's, or a wake's. The request
/// changed nothing, and a client that has to get its message in sends it
/// again once the session is idle.
pub const TURN_IN_PROGRESS: &str = "a turn is already in progress for this session";

fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// Ordering authority for a session's effective permission mode. Revisions are
/// compared only within the same daemon incarnation and session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModeStamp {
    pub incarnation: String,
    pub revision: u64,
}

/// What a rewind's file restore did to the workspace. The lists name paths
/// relative to the session's working directory.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodeRestore {
    /// Files written back from the snapshot.
    pub restored: Vec<String>,
    /// Files removed because the snapshot does not have them.
    pub removed: Vec<String>,
    /// Files the restore left alone, with why: ignored now, or a parent
    /// directory that is a symlink.
    pub skipped: Vec<SkippedPath>,
}

/// One path a restore skipped, and the reason in one short line.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkippedPath {
    pub path: String,
    pub reason: String,
}

/// The refusals a client tells apart: `ServerEvent::Error` carries one when
/// the daemon knows why it refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    /// The session id a client chose for a new session is taken.
    SessionExists,
    /// Another client owns the session's input: this connection only reads.
    NotOwner,
    /// No agent has the name the request gave.
    UnknownAgent,
    /// No permission mode has the name the request gave, or the one the
    /// named agent starts in.
    UnknownPermissionMode,
    /// The permission mode needs a reviewer the user has not named.
    ReviewerNotConfigured,
    /// A daemon reload is in progress: admission is closed until it
    /// commits or reopens. The request can be sent again afterwards.
    HandoffInProgress,
    /// A code from a newer daemon.
    #[serde(other)]
    Other,
}

fn is_zero_count(n: &usize) -> bool {
    *n == 0
}

/// What runs for a session besides its turn: what stops when the session
/// ends. Each is a count.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionWork {
    /// Child agents running in the background.
    #[serde(default)]
    pub agents: u32,
    /// Monitors that have not ended.
    #[serde(default)]
    pub monitors: u32,
    /// Background jobs still running.
    #[serde(default)]
    pub jobs: u32,
    /// Teams of the session.
    #[serde(default)]
    pub teams: u32,
}

impl SessionWork {
    /// Nothing runs.
    pub fn is_idle(&self) -> bool {
        *self == Self::default()
    }
}

/// A resumable session adjacent to this conversation in the fork tree.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HistoryBranch {
    pub session_id: String,
    pub title: String,
    pub relation: BranchRelation,
    /// One-based split point, only when both transcripts still contain
    /// the same prompt there. Older logs can lack the original turn count.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_turn: Option<usize>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BranchRelation {
    Source,
    Fork,
    Sibling,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum ServerEvent {
    DevelopmentStatus {
        status: Box<super::development::DevelopmentStatus>,
    },
    ChildObservationRejected {
        observer_id: String,
        parent_session_id: String,
        child_session_id: String,
        reason: String,
    },
    /// A scoped presentation stream. Never grants input or approval authority.
    ChildObservation {
        observer_id: String,
        parent_session_id: String,
        child_session_id: String,
        snapshot: bool,
        events: Vec<ServerEvent>,
        ended: bool,
        /// With the snapshot of a finished child's saved transcript: how many
        /// messages come before the ones it holds, which `LoadTranscript` of
        /// the child pages in.
        #[serde(default, skip_serializing_if = "is_zero_count")]
        earlier: usize,
    },
    SessionOpened {
        session_id: String,
        /// The newest messages of the transcript, oldest first: about a
        /// quarter of a megabyte of them, and at least one.
        messages: Vec<TranscriptMessage>,
        /// How many messages come before `messages`. `LoadTranscript` pages
        /// them in. 0 when `messages` is the whole transcript.
        #[serde(default)]
        earlier: usize,
        permission_mode: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mode_stamp: Option<ModeStamp>,
        usage_total: Usage,
        last_context_tokens: u32,
        /// What the session has cost in US dollars. `None` when a response
        /// could not be priced, and from older daemons.
        #[serde(default)]
        session_cost: Option<f64>,
        /// Working directory at session creation. Absent on older daemons.
        #[serde(default)]
        working_dir: Option<String>,
        /// Active provider name. Absent on older daemons.
        #[serde(default)]
        provider: Option<String>,
        /// Active model name. Absent on older daemons.
        #[serde(default)]
        model: Option<String>,
        /// Reasoning effort the session runs with. Absent on older daemons.
        #[serde(default)]
        reasoning_effort: Option<ReasoningEffort>,
        /// Effective context window for `model`, from the daemon's model
        /// catalog (served figure over registry fallback). Absent on older
        /// daemons or when the model is unknown to the catalog.
        #[serde(default)]
        context_window: Option<u32>,
        /// Config files loaded (global then project), in order. Absent on
        /// older daemons.
        #[serde(default)]
        config_paths: Vec<String>,
        /// The plugins the session runs with: the per-client set plus the
        /// session's project and `--plugin-dir` plugins. The enabled ones
        /// come first, in the order they load. Absent on older daemons.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        plugins: Option<Vec<PluginInfo>>,
        /// The project's config the session ran, for the UI to run the same
        /// bytes. Absent when the session has no project config.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project: Option<rb_schema::plugin::ProjectConfig>,
    },
    SessionClosed {
        session_id: String,
    },
    SessionList {
        sessions: Vec<SessionSummary>,
    },
    /// One bounded page. `next` is the first message not yet searched.
    SessionSearchResults {
        request_id: u64,
        hits: Vec<crate::SearchHit>,
        scanned: usize,
        skipped: usize,
        next: Option<crate::SearchCursor>,
    },
    SessionRenamed {
        session_id: String,
        title: String,
    },
    SessionDeleted {
        session_id: String,
    },
    SessionExported {
        session_id: String,
        /// Absolute path of the file written.
        path: String,
    },

    MessageAdded {
        message: TranscriptMessage,
    },

    AssistantMessageStart,
    AssistantTextDelta {
        text: String,
    },
    /// Optional live label for the current folded thinking block.
    AssistantThinkingSummary {
        text: String,
    },
    AssistantThinkingDelta {
        text: String,
    },
    AssistantToolUseStart {
        id: String,
        name: String,
    },
    AssistantToolUseDelta {
        id: String,
        partial_json: String,
    },
    AssistantToolUseStop {
        id: String,
    },
    AssistantMessageFinished {
        message: TranscriptMessage,
    },

    UsageUpdated {
        turn: Usage,
        session_total: Usage,
        last_context_tokens: u32,
        /// What the session has cost in US dollars; see `SessionOpened`.
        #[serde(default)]
        session_cost: Option<f64>,
        /// Where the tokens of the request this response answers went, as it
        /// was assembled. `None` for a response whose request is not the
        /// conversation's own (a compaction summary).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        breakdown: Option<ContextBreakdown>,
        /// The ledger row the response added, for a client that lists the
        /// session's spend. `None` when the response was not booked.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        spend: Option<ResponseSpend>,
    },
    /// The session's spend, asked for with `CostReport`: one row per model
    /// response, the totals per model, and what the session has cost.
    CostReport {
        session_id: String,
        turns: Vec<ResponseSpend>,
        models: Vec<ModelUsage>,
        /// What the session has cost in US dollars; see `SessionOpened`.
        #[serde(default)]
        session_cost: Option<f64>,
    },
    /// Account-level subscription usage for the active provider, when it
    /// exposes one (ChatGPT/Codex 5-hour window + weekly cap). Emitted
    /// best-effort by the daemon; absent for providers without a
    /// subscription usage surface. Carries the last-known snapshot, so a
    /// transient fetch failure simply leaves the previous value in place.
    SubscriptionUsageUpdated {
        usage: SubscriptionUsage,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider: Option<String>,
    },
    /// The daemon began summarizing the conversation.
    CompactionStarted {
        trigger: CompactionTrigger,
    },
    /// The conversation was compacted. `message` is the display-only boundary
    /// message (a `Compaction` block) the daemon appended to the transcript;
    /// `last_context_tokens` is the context estimate after it.
    CompactionFinished {
        trigger: CompactionTrigger,
        message: TranscriptMessage,
        last_context_tokens: u32,
    },
    /// Compaction failed or was cancelled. Nothing changed in the session.
    CompactionFailed {
        trigger: CompactionTrigger,
        error: String,
    },

    ProviderUsageList {
        session_id: String,
        request_id: String,
        /// Daemon-observed account/registration revision at query time.
        epoch: u64,
        providers: std::collections::BTreeMap<String, rb_schema::usage::ProviderUsage>,
    },
    /// A daemon-observed account or registration mutation invalidated usage.
    ProviderUsageInvalidated {
        epoch: u64,
    },
    /// A bounded query failed; the client must stop its matching spinner.
    ProviderUsageFailed {
        session_id: String,
        request_id: String,
    },
    ProviderList {
        providers: Vec<ProviderInfo>,
        current: String,
    },
    ProviderChanged {
        provider: String,
        model: String,
        /// Effective context window for `model`, from the daemon's model
        /// catalog (served figure over registry fallback). Absent on older
        /// daemons or when the model is unknown to the catalog.
        #[serde(default)]
        context_window: Option<u32>,
    },
    /// Authorize URL for an in-progress provider OAuth login. The client
    /// displays it so the user can complete sign-in if the browser did not
    /// open on its own.
    ProviderLoginUrl {
        url: String,
    },
    /// Terminal result of a provider OAuth login triggered via
    /// `ProviderLogin`. On success the daemon has already emitted the
    /// `ProviderChanged` for the switch.
    ProviderLoginResult {
        provider: String,
        ok: bool,
        #[serde(default)]
        message: Option<String>,
    },
    /// Signals that a `VerifyProviders` pass has finished (all in-flight
    /// endpoint probes settled). The client clears its "verifying…" state; any
    /// providers still `Unverified` genuinely could not be confirmed.
    ProviderVerificationDone,
    ModelList {
        provider: String,
        models: Vec<String>,
        current: String,
        /// "cached" when the list came from a live /v1/models fetch,
        /// "configured" when it fell back to the hardcoded list.
        /// Omitted (defaults to "configured") on older daemons.
        #[serde(default)]
        source: ModelListSource,
        /// Effective context window for `current`, from the daemon's model
        /// catalog (served figure over registry fallback). Absent on older
        /// daemons or when the model is unknown to the catalog.
        #[serde(default)]
        context_window: Option<u32>,
        /// What the catalog knows of each model, keyed as `models` names it.
        /// A model the catalog does not know has no entry. Absent on older
        /// daemons.
        #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
        details: std::collections::BTreeMap<String, ModelDetail>,
    },
    ModelChanged {
        model: String,
        /// Effective context window for `model`, from the daemon's model
        /// catalog (served figure over registry fallback). Absent on older
        /// daemons or when the model is unknown to the catalog.
        #[serde(default)]
        context_window: Option<u32>,
    },
    /// The session's reasoning effort changed.
    ReasoningEffortChanged {
        effort: ReasoningEffort,
    },

    PermissionModeList {
        modes: Vec<PermissionModeInfo>,
        current: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        picker_id: Option<u64>,
    },
    PermissionModeChanged {
        mode: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mode_stamp: Option<ModeStamp>,
    },
    /// The mode `mode` cannot run: its reviewer names no provider or model
    /// (`missing` says which), and nothing picks one the user did not name.
    /// With `fallback`, the session runs in that mode instead, and goes back
    /// to `mode` once a reload finds the reviewer named; without, a switch
    /// to `mode` was refused and the session's mode did not change.
    ModeUnavailable {
        session_id: String,
        mode: String,
        /// What the mode shows as its name (`Auto`).
        label: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        fallback: Option<String>,
        missing: Vec<String>,
    },
    /// The answer to `GetSettings` and `SetSettings`.
    Settings {
        session_id: String,
        /// The user's `settings.json`.
        file: String,
        fields: Vec<crate::SettingField>,
        /// Why a change was refused (nothing was written), or why the file
        /// could not be read.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    PermissionsReloaded {
        session_id: String,
        mode: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mode_stamp: Option<ModeStamp>,
        /// Config files loaded (global then project), in order. Absent on
        /// older daemons.
        #[serde(default)]
        config_paths: Vec<String>,
    },

    /// Answer to `SetRunOptions`: the options are in effect.
    RunOptionsSet {
        session_id: String,
    },

    /// The session's workspace directories: the working directory first,
    /// then the directories added to it. Sent after `SessionOpened` and in
    /// answer to `AddDir` and `ListDirs`.
    WorkspaceRoots {
        session_id: String,
        roots: Vec<WorkspaceRootInfo>,
        /// A line for the transcript: what an `AddDir` did, or the listing a
        /// `ListDirs` asked for. `None` when the event only refreshes state.
        #[serde(default)]
        notice: Option<String>,
    },

    AgentList {
        agents: Vec<AgentInfo>,
    },
    /// The answer to `GetPrompt`.
    PromptReport {
        session_id: String,
        report: rb_schema::prompt::PromptReport,
    },
    PipelineList {
        pipelines: Vec<PipelineInfo>,
    },
    RunList {
        runs: Vec<RunInfo>,
    },

    ToolExecuted {
        tool: String,
        args: serde_json::Value,
        result: String,
    },
    ToolError {
        tool: String,
        args: serde_json::Value,
        error: String,
    },
    /// A tool call was refused by the permission policy, before it ran: the
    /// mode denies it, or it would ask and the session has no one to ask.
    /// `ToolError` follows with the result the model sees. A call cancelled
    /// only because another call in its batch was denied does not get this.
    ToolDenied {
        tool: String,
        args: serde_json::Value,
        reason: String,
    },
    /// The auto reviewer starts judging a tool call the gate did not settle.
    /// Display only: the verdict follows as a result, a card or a denial.
    /// One event per reviewed call, sent before the reviews of the batch run.
    ToolReviewStarted {
        tool_use_id: String,
    },
    /// The auto reviewer's provider circuit opened (`open = true`) or closed
    /// again. While it is open no call is reviewed: every one that would
    /// have been is the user's card. The circuit is the session's: a run
    /// that keeps a call back while it is open says so again.
    AutoReviewCircuit {
        open: bool,
    },
    /// See [`TurnEvent::AutoReviewNotice`].
    AutoReviewNotice {
        notice: rb_schema::event::AutoReviewNotice,
    },
    /// A request failed for a transient reason before any content arrived,
    /// and the provider layer sends it again at `retry_at` (milliseconds
    /// since the Unix epoch). Display only: a client shows the wait until
    /// the request's next event supersedes it.
    ProviderRetry {
        /// Which retry this is, counting from 1.
        attempt: u32,
        max_retries: u32,
        cause: RetryCause,
        /// The HTTP status of the failed attempt, when it had one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status: Option<u16>,
        reason: String,
        delay_ms: u64,
        retry_at: u64,
    },

    /// A slice of the live output of a running tool call (`shell`). Display
    /// only: the model never sees it and the final `tool_result` replaces it.
    /// The daemon coalesces output by time and size, so a chatty command cannot
    /// flood the socket. Anything it had to drop is counted in
    /// `skipped_bytes`.
    ToolOutputDelta {
        tool_use_id: String,
        text: String,
        #[serde(default, skip_serializing_if = "is_zero")]
        skipped_bytes: u64,
    },
    /// A background job started or changed state.
    JobUpdated {
        session_id: String,
        job: JobInfo,
    },
    /// Every background job of a session, oldest first. Answers `ListJobs`
    /// and goes to a client that attaches to a session.
    JobList {
        session_id: String,
        jobs: Vec<JobInfo>,
    },

    BatchApprovalRequested {
        session_id: String,
        items: Vec<BatchApprovalItem>,
        held_allow: Vec<HeldToolInfo>,
    },

    /// Independent approval cards that were answered or withdrawn.
    BatchApprovalResolved {
        session_id: String,
        approval_ids: Vec<String>,
    },

    TurnCancelled {
        session_id: String,
    },
    /// A turn stopped because it reached the `max_turns` set by
    /// `SetRunOptions`. `TurnReady` follows, as for any ended turn.
    TurnLimitReached {
        session_id: String,
        max_turns: u32,
    },

    // ---- runtime team events ----
    TeamList {
        teams: Vec<RuntimeTeamInfo>,
    },
    TeamCreated {
        team_id: String,
        name: String,
        members: Vec<RuntimeTeamMemberInfo>,
    },
    TeamMemberAdded {
        team_id: String,
        member: RuntimeTeamMemberInfo,
    },
    TeamMemberDropped {
        team_id: String,
        member: String,
    },
    TeamMemberAssigned {
        team_id: String,
        member: String,
        child_session_id: String,
    },
    TeamMessageAdded {
        message: TeamMessageView,
    },

    /// Broadcast on the *parent* session's bus when the parent's agent
    /// loop spawns a child. The `surface` hint tells the TUI whether
    /// to render an inline status (sub-agents, default) or open a
    /// dedicated tmux pane (team members, pipeline nodes).
    ChildSpawned {
        parent_session_id: String,
        child_session_id: String,
        agent: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        focus: Option<String>,
        /// The parent's spawn call, when this run was started by one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_tool_use_id: Option<String>,
        /// `Inline` for short-lived sub-agents the lead awaits; `Pane`
        /// for long-running team members or pipeline nodes the user
        /// is expected to watch directly.
        #[serde(default)]
        surface: rb_schema::session::SpawnSurface,
    },
    /// Broadcast on the *parent* session's bus when a previously-spawned
    /// child's run finishes (success or failure).
    ChildFinished {
        parent_session_id: String,
        child_session_id: String,
        agent: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        focus: Option<String>,
        is_error: bool,
        /// Terminal outcome; absent on older daemons.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status: Option<rb_schema::transcript::AgentNoticeStatus>,
    },

    /// Sent in response to `AttachSession`. Carries the newest part of the
    /// attached session's transcript, as `SessionOpened` does, so the new
    /// client can render context, and `is_input_owner` to tell the client
    /// whether `SendMessage` is allowed (only the first attacher may type).
    AttachAccepted {
        session_id: String,
        /// Authoritative runtime mode and publication order. Absent on older daemons.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        permission_mode: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mode_stamp: Option<ModeStamp>,
        transcript: Vec<TranscriptMessage>,
        /// How many messages come before `transcript`.
        #[serde(default)]
        earlier: usize,
        is_input_owner: bool,
        /// Active provider name. Absent on older daemons.
        #[serde(default)]
        provider: Option<String>,
        /// Active model name. Absent on older daemons.
        #[serde(default)]
        model: Option<String>,
        /// Reasoning effort the session runs with. Absent on older daemons.
        #[serde(default)]
        reasoning_effort: Option<ReasoningEffort>,
        /// The plugins the session runs with, as `SessionOpened` carries
        /// them. Absent on older daemons.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        plugins: Option<Vec<PluginInfo>>,
        /// The project's config, as `SessionOpened` carries it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project: Option<rb_schema::plugin::ProjectConfig>,
    },
    AttachRejected {
        session_id: String,
        reason: String,
    },
    /// Answer to `Subscribe`: the connection is attached. With `replayed`
    /// the events after the client's `from_seq` came before this answer and
    /// `transcript` is empty. Without it the daemon no longer held them and
    /// `transcript` is the newest part of the session's transcript, as
    /// `AttachAccepted` carries it, with `earlier` messages before it.
    /// `last_seq` is the last event of the stream so far.
    Subscribed {
        session_id: String,
        /// Authoritative runtime mode and publication order. Absent on older daemons.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        permission_mode: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mode_stamp: Option<ModeStamp>,
        is_input_owner: bool,
        #[serde(default)]
        provider: Option<String>,
        #[serde(default)]
        model: Option<String>,
        #[serde(default)]
        reasoning_effort: Option<ReasoningEffort>,
        replayed: bool,
        #[serde(default)]
        transcript: Vec<TranscriptMessage>,
        #[serde(default)]
        earlier: usize,
        last_seq: u64,
        /// The plugins the session runs with, as `AttachAccepted` carries
        /// them, so a client that attaches builds the session's UI layers.
        /// Absent on older daemons.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        plugins: Option<Vec<PluginInfo>>,
        /// The project's config, as `AttachAccepted` carries it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project: Option<rb_schema::plugin::ProjectConfig>,
    },
    /// Answer to `GetSessionStatus`.
    SessionStatus {
        session_id: String,
        /// The daemon has the session in memory.
        live: bool,
        /// A client owns the session's input, so it is open somewhere.
        held: bool,
        /// The session has work that closing or reopening it would lose: a
        /// turn in flight, an armed monitor, an async agent or a team.
        /// Absent from older daemons, which never reported it.
        #[serde(default)]
        busy: bool,
        /// The connections that hold the session open: every attached
        /// client, of any kind, and one that asked to close it when it
        /// ends. A top-level session ends when the last one lets go.
        #[serde(default)]
        clients: u32,
        /// A turn runs in it now.
        #[serde(default)]
        turn: bool,
        /// What runs for it besides a turn, which ending it stops.
        #[serde(default)]
        work: SessionWork,
    },
    DetachAcknowledged {
        session_id: String,
    },
    /// Answer to `ListLive`.
    LiveSessions {
        sessions: Vec<LiveSession>,
    },
    /// Answer to `ListClients`, and part of every attach: the clients of the
    /// session now. `you` is the id of the client the event goes to, when it
    /// is attached to the session.
    ClientList {
        session_id: String,
        clients: Vec<ClientInfo>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        you: Option<u64>,
    },
    /// Answer to `ResolveSession`. `session_id` is the id asked about,
    /// `root` the top-level session it belongs to, and `child` the child
    /// agent it names (the id asked about) when it is not the root itself.
    SessionResolved {
        session_id: String,
        root: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        child: Option<String>,
    },
    /// To the session's clients: a client attached. Not sent to the client
    /// itself, which starts from `ClientList`.
    ClientAttached {
        session_id: String,
        client: ClientInfo,
    },
    /// To the session's clients: a client detached, or a hold kept for one
    /// ended.
    ClientDetached {
        session_id: String,
        client_id: u64,
    },
    /// To the session's clients: a client moved its focus to a child agent,
    /// or back to the session (`None`).
    ClientFocused {
        session_id: String,
        client_id: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        focus: Option<String>,
    },
    /// To the session's clients: the input moved to another client, because
    /// the one that owned it left.
    InputOwnerChanged {
        session_id: String,
        client_id: u64,
    },
    /// To the client that was detached by another one (`DetachClient`),
    /// before it is detached.
    Detached {
        session_id: String,
        by: ClientRef,
    },
    /// To every attached client: a top-level session became live.
    SessionLive {
        session_id: String,
    },
    /// To every attached client: a top-level session ended.
    SessionEnded {
        session_id: String,
    },

    /// Emitted after a turn fully completes (success, error, or cancel) and
    /// the session's `active_turns` slot has been freed. Not emitted when the
    /// turn only paused for a tool approval: the turn is not over, and the
    /// approval continuation emits it when it ends. A message waiting in the
    /// session's queue starts the next turn right after it.
    TurnReady {
        session_id: String,
    },
    VersionInfo {
        version: String,
        /// Sessions with an in-flight turn. `None` when the daemon
        /// predates the field.
        #[serde(default)]
        active_turns: Option<usize>,
        /// Open client connections, including the one making this
        /// request. `None` when the daemon predates the field.
        #[serde(default)]
        attached_clients: Option<usize>,
        /// The daemon's `PROTOCOL_VERSION`. `None` when the daemon predates
        /// the field, as do the three below.
        #[serde(default)]
        protocol: Option<u32>,
        /// The provider and model a new session gets when the client names
        /// none.
        #[serde(default)]
        default_provider: Option<String>,
        #[serde(default)]
        default_model: Option<String>,
        /// Whether `openai-chatgpt`, the provider that signs in through a
        /// browser, has no stored sign-in. A client that opens a session on
        /// it asks the daemon for `ProviderLogin` first.
        #[serde(default)]
        login_required: Option<bool>,
    },

    Info {
        message: String,
    },
    Error {
        message: String,
        /// Why the request was refused, for a client that acts on the reason
        /// instead of reading the message. Absent on an error with no code,
        /// and from a daemon that predates the field.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        code: Option<ErrorCode>,
    },

    /// Result of a `RefineDictation` request: the cleaned-up transcript,
    /// ready for the client to insert at the cursor.
    DictationRefined {
        text: String,
    },

    /// Answer to `LoadTranscript`: the messages just before `before`, oldest
    /// first, and how many come before them. A client that holds `before`
    /// as its first message puts them in front of it. `missing` says
    /// `before` is no longer in the transcript: a rewind cut it, and the
    /// event that said so replaces the client's transcript. `messages` is
    /// empty then.
    TranscriptPage {
        session_id: String,
        before: String,
        messages: Vec<TranscriptMessage>,
        earlier: usize,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        missing: bool,
    },
    /// Answer to `ListTurns`.
    TurnList {
        session_id: String,
        /// Send this back with `RewindSession` or `ForkSession`.
        revision: u64,
        turns: Vec<TurnInfo>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        branches: Vec<HistoryBranch>,
        /// Why the workspace's files are not snapshotted, when they are
        /// not: the counts above are zero because a rewind of this
        /// workspace cannot restore files, not because no turn changed
        /// any. Absent when snapshots are on or off by choice.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        snapshot_refusal: Option<String>,
    },
    /// The session was cut back and its state is what this event says. Every
    /// attached client replaces its transcript and settings with it.
    SessionRewound {
        session_id: String,
        revision: u64,
        /// How many messages left the transcript.
        removed_messages: usize,
        /// The newest messages of what is left, as `SessionOpened` carries
        /// them, with `earlier` messages before them.
        messages: Vec<TranscriptMessage>,
        #[serde(default)]
        earlier: usize,
        permission_mode: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mode_stamp: Option<ModeStamp>,
        usage_total: Usage,
        last_context_tokens: u32,
        #[serde(default)]
        session_cost: Option<f64>,
        provider: String,
        model: String,
        #[serde(default)]
        reasoning_effort: Option<ReasoningEffort>,
        #[serde(default)]
        context_window: Option<u32>,
        /// What restoring the turn's files did. Absent when the rewind
        /// restored no code.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        code: Option<CodeRestore>,
        /// A line for the transcript when the daemon could not restore a
        /// setting, for instance a model whose provider no longer builds.
        #[serde(default)]
        notice: Option<String>,
    },
    /// Answer to `ForkSession`.
    SessionForked {
        source_session_id: String,
        session_id: String,
        /// Messages copied.
        message_count: usize,
    },
    /// A `RewindSession` or `ForkSession` the daemon did not do. Nothing
    /// changed.
    HistoryRefused {
        session_id: String,
        op: HistoryOp,
        reason: HistoryRefusal,
        message: String,
    },
    /// Answer to `ApplyChildChanges`: what applying an isolated child's
    /// changes did. `applied` names the paths written into or removed from
    /// the workspace, `already_applied` the asked paths an earlier apply
    /// wrote and the copy has not moved since (nothing was done to them
    /// again), `conflicts` the paths the three-way merge did not settle
    /// (nothing was applied), `refused` the paths the apply would not write
    /// (protected configuration, or paths the restore's rules left alone)
    /// and `workspace_removed` says whether the child's copy was taken
    /// away: a full apply or a discard takes it, a partial apply keeps it
    /// for the rest.
    ChildChangesApplied {
        session_id: String,
        spawn_id: String,
        applied: Vec<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        already_applied: Vec<String>,
        conflicts: Vec<SkippedPath>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        refused: Vec<SkippedPath>,
        workspace_removed: bool,
    },
    /// Answer to `ListChildChanges`: the files an isolated child's copy
    /// holds against the base it started from. `workspace` is the copy
    /// itself, `files` the changed paths with their line counts,
    /// `skipped` the paths the copy never covered and `truncated` whether
    /// the list was cut at the cap. `applied` says whether every changed
    /// path has been applied to the parent's workspace already.
    ChildChangesListed {
        session_id: String,
        spawn_id: String,
        workspace: String,
        files: Vec<crate::ChildFileChange>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        skipped: Vec<SkippedPath>,
        #[serde(default)]
        truncated: bool,
        #[serde(default)]
        applied: bool,
    },
    /// The user approved a plan with the fresh-session choice. The daemon
    /// saved `session_id`, an empty session in the same directory with the
    /// same workspace roots and model, and ended the turn that planned. A
    /// client that follows the work opens it and sends `prompt` as its first
    /// message. The prompt is the plan, framed for a model with no memory of
    /// the planning.
    PlanHandoff {
        source_session_id: String,
        session_id: String,
        prompt: String,
    },
    /// The session's MCP servers, at session open and in answer to
    /// `McpStatus` and `McpServerAction`. `problems` are what reading the
    /// server files found: a file that does not parse, an entry dropped, an
    /// entry one file replaced in another.
    McpServers {
        session_id: String,
        servers: Vec<McpServerInfo>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        problems: Vec<String>,
    },
    /// One MCP server changed: its state, its tools or its prompts.
    McpServerStatus {
        session_id: String,
        server: McpServerInfo,
    },
    /// The resources of the session's MCP servers.
    McpResources {
        session_id: String,
        resources: Vec<McpResourceInfo>,
    },
    /// Open this URL to sign in to an MCP server. The daemon waits for the
    /// redirect on a loopback port, or for `McpAuthCallback`.
    McpAuthUrl {
        session_id: String,
        server: String,
        url: String,
    },
    /// One note of the note message just added (`MessageAdded` carries its
    /// text). One event per note, in the order of the message's blocks.
    MessageInjected {
        /// Where the note message is in the transcript.
        message_index: usize,
        key: String,
        source: String,
        /// The note's `kind`, under another name: `kind` is the tag of the
        /// protocol 2 message that carries an event.
        note_kind: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        attach: Option<String>,
        lifetime: NoteLifetime,
        /// Bytes of the note's text.
        bytes: usize,
    },
    /// A hook changed a tool call or its result.
    HookPatched {
        tool_use_id: String,
        /// `tool.call` or `tool.result`.
        event: String,
        /// The hook's id.
        owner: String,
        change: PatchChange,
    },
    /// The session's status changed: the snapshot is complete, a client
    /// replaces what it holds. Also answers an attach and a session open
    /// with the status as it is.
    StatusChanged {
        status: StatusSnapshot,
    },
    /// The plugins `ListPlugins` asked for.
    PluginList {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
        plugins: Vec<PluginInfo>,
    },
    /// The tools a session serves to an MCP client.
    ServedTools {
        session_id: String,
        tools: Vec<ToolDescriptor>,
    },
    /// The tools a session serves to an MCP client may be different now. A
    /// client that asked with `WatchServedTools` lists them again.
    ServedToolsChanged {
        session_id: String,
    },
    /// The end of a served tool call. A denial and a tool's own failure are
    /// results with `is_error` set. `status` names the calls that did not
    /// reach a tool.
    ServedToolResult {
        call_id: String,
        text: String,
        is_error: bool,
        #[serde(default, skip_serializing_if = "ServedToolStatus::is_done")]
        status: ServedToolStatus,
        /// The pictures the tool returned, as the session stored them.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<ImagePayload>,
    },
    /// A served call is still waiting, for instance on an approval. It keeps
    /// an MCP client from timing the call out.
    ServedToolProgress {
        call_id: String,
        message: String,
    },
    /// Correlated child-mailbox receipt. Accepted is admission, not delivery.
    ChildSteerReceipt {
        parent_id: String,
        child_id: String,
        action_id: String,
        status: super::ChildSteerStatus,
    },
    /// The answer to `SubmitInput`: what the daemon did with the message.
    InputAdmitted {
        session_id: String,
        client_msg_id: String,
        /// Admission order within the session, from 1.
        seq: u64,
        /// How the message will be delivered. A steer sent while the turn
        /// cannot take one (it is compacting) is admitted as `queue`, and
        /// `note` says why.
        delivery: Delivery,
        outcome: Admission,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
    },
    /// A daemon swap moved on: requested, waiting on work, switching,
    /// committed, rolled back or cancelled. Every attached client hears it,
    /// and an attach after a swap is told its outcome again.
    DaemonSwap {
        event: crate::swap::SwapEvent,
    },
    /// What the daemon's update check found or did.
    Update {
        event: crate::swap::UpdateEvent,
    },
    /// The daemon is about to exit for a successor running `to_build`. The
    /// connection drops next: a client keeps its screen and reconnects.
    Restarting {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        to_build: Option<String>,
    },
    /// This input was definitely not admitted. Retry requires a new explicit
    /// submission; clients must not silently replay it after reconnect.
    InputRejected {
        session_id: String,
        client_msg_id: String,
        message: String,
    },
    /// The input may have reached disk, but durability is not confirmed. Keep
    /// its id and payload for idempotent recovery rather than a new submission.
    InputAdmissionUncertain {
        session_id: String,
        client_msg_id: String,
        message: String,
    },
    /// The session's queue as it stands. Sent to every client of the session
    /// after each change, with an attach, and as the answer to `ListQueue`
    /// and `EditQueued`. Each one is complete: a client replaces what it
    /// holds.
    InputQueue {
        session_id: String,
        items: Vec<QueuedInput>,
    },
    /// A queued message reached the model: it is in the transcript now.
    InputDelivered {
        session_id: String,
        client_msg_id: String,
        seq: u64,
        /// How it was admitted.
        delivery: Delivery,
        /// It began a turn: nothing ran for it to join.
        starts_turn: bool,
    },
    /// The answer to `RemoveQueued`: the message that left the queue.
    InputRemoved {
        session_id: String,
        item: QueuedInput,
    },
    /// A question for the user. It waits until a client answers it with
    /// `Answer`, and a client that attaches later is sent it again.
    Question {
        question: Question,
    },
    /// Question `id` was answered, by this client or another, or its asker
    /// went away. A client takes it off the screen.
    QuestionClosed {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
        /// The option it was answered with. `None` when nobody answered.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        choice: Option<String>,
    },
    /// The answer to `ListCommands`, and the roster a session opens and
    /// reloads with.
    CommandList {
        session_id: String,
        commands: Vec<CommandInfo>,
    },
    /// What a command says to the user: shown, never sent to the model and
    /// not kept in the transcript.
    CommandReply {
        session_id: String,
        /// The command's full name.
        command: String,
        text: String,
    },
    /// The answer to `RunCommand` once the command ended or its turn
    /// started, to the client that ran it only. Without it a client cannot
    /// tell a command that is over from one that still runs.
    CommandDone {
        session_id: String,
        /// The name the request gave.
        command: String,
        /// The command asked for a turn, and it runs in the slot the
        /// command held: the turn's events and `TurnReady` follow. False
        /// when nothing more comes.
        turn: bool,
    },
    /// A plugin's daemon half sent its UI half a payload (`rb.emit`). The
    /// daemon keeps the latest one per session, plugin and name, and sends
    /// the set again to a client that opens or attaches to the session. A
    /// client keeps it under `plugins[plugin][name]` and ignores a plugin it
    /// does not know. It is pushed, not an event of the session's stream, so
    /// it takes no `seq` and no place in the events a resuming client is
    /// sent. Nothing in the core sends or reads it.
    Plugin {
        /// `None`: from the daemon's own VM, for every client.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
        plugin: String,
        name: String,
        payload: serde_json::Value,
    },
    /// The answer to `PluginRequest`: what the handler returned, or why
    /// there is no such answer.
    PluginReply {
        /// The request's `id`.
        id: u64,
        plugin: String,
        method: String,
        #[serde(default)]
        result: serde_json::Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    /// The answer to `ReloadDaemonScripts`: the daemon runs a VM built from
    /// the files as they are now. `plugins` is the set every client gets.
    DaemonScriptsReloaded {
        plugins: Vec<PluginInfo>,
        /// What the new VM's files and plugins got wrong, one line each with
        /// its `file:line`. The VM runs anyway, as a start would load it.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        problems: Vec<String>,
    },
    /// A script asked clients to show a line (`rb.notify`). Pushed like
    /// `Plugin`: it takes no `seq` and a client that is not attached when it
    /// is sent never sees it. Nothing the model reads.
    PluginNotice {
        /// `None`: from the daemon's own VM, for every client.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
        /// Who asked: `user`, `project` or `plugin:<name>`.
        source: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        text: String,
        #[serde(default)]
        level: NoticeLevel,
        /// The script asked for a notification of the desktop's, if the
        /// client can raise one.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        desktop: bool,
    },
}

/// A turn event becomes the `ServerEvent` of the same name and fields, so a
/// host that forwards turn events to clients keeps the wire as it is.
impl From<TurnEvent> for ServerEvent {
    fn from(event: TurnEvent) -> Self {
        match event {
            TurnEvent::MessageAdded { message } => ServerEvent::MessageAdded { message },
            TurnEvent::AssistantMessageStart => ServerEvent::AssistantMessageStart,
            TurnEvent::AssistantTextDelta { text } => ServerEvent::AssistantTextDelta { text },
            TurnEvent::AssistantThinkingDelta { text } => {
                ServerEvent::AssistantThinkingDelta { text }
            }
            TurnEvent::AssistantToolUseStart { id, name } => {
                ServerEvent::AssistantToolUseStart { id, name }
            }
            TurnEvent::AssistantToolUseDelta { id, partial_json } => {
                ServerEvent::AssistantToolUseDelta { id, partial_json }
            }
            TurnEvent::AssistantToolUseStop { id } => ServerEvent::AssistantToolUseStop { id },
            TurnEvent::AssistantMessageFinished { message } => {
                ServerEvent::AssistantMessageFinished { message }
            }
            TurnEvent::UsageUpdated {
                turn,
                session_total,
                last_context_tokens,
                session_cost,
                breakdown,
                spend,
            } => ServerEvent::UsageUpdated {
                turn,
                session_total,
                last_context_tokens,
                session_cost,
                breakdown,
                spend,
            },
            TurnEvent::SubscriptionUsageUpdated { usage, provider } => {
                ServerEvent::SubscriptionUsageUpdated { usage, provider }
            }
            TurnEvent::CompactionStarted { trigger } => ServerEvent::CompactionStarted { trigger },
            TurnEvent::CompactionFinished {
                trigger,
                message,
                last_context_tokens,
            } => ServerEvent::CompactionFinished {
                trigger,
                message,
                last_context_tokens,
            },
            TurnEvent::CompactionFailed { trigger, error } => {
                ServerEvent::CompactionFailed { trigger, error }
            }
            TurnEvent::ToolExecuted { tool, args, result } => {
                ServerEvent::ToolExecuted { tool, args, result }
            }
            TurnEvent::ToolError { tool, args, error } => {
                ServerEvent::ToolError { tool, args, error }
            }
            TurnEvent::ToolDenied { tool, args, reason } => {
                ServerEvent::ToolDenied { tool, args, reason }
            }
            TurnEvent::ToolReviewStarted { tool_use_id } => {
                ServerEvent::ToolReviewStarted { tool_use_id }
            }
            TurnEvent::AutoReviewCircuit { open } => ServerEvent::AutoReviewCircuit { open },
            TurnEvent::AutoReviewNotice { notice } => ServerEvent::AutoReviewNotice { notice },
            TurnEvent::ProviderRetry {
                attempt,
                max_retries,
                cause,
                status,
                reason,
                delay_ms,
                retry_at,
            } => ServerEvent::ProviderRetry {
                attempt,
                max_retries,
                cause,
                status,
                reason,
                delay_ms,
                retry_at,
            },
            TurnEvent::ToolOutputDelta {
                tool_use_id,
                text,
                skipped_bytes,
            } => ServerEvent::ToolOutputDelta {
                tool_use_id,
                text,
                skipped_bytes,
            },
            TurnEvent::TurnLimitReached {
                session_id,
                max_turns,
            } => ServerEvent::TurnLimitReached {
                session_id,
                max_turns,
            },
            TurnEvent::MessageInjected {
                message_index,
                key,
                source,
                note_kind,
                attach,
                lifetime,
                bytes,
            } => ServerEvent::MessageInjected {
                message_index,
                key,
                source,
                note_kind,
                attach,
                lifetime,
                bytes,
            },
            TurnEvent::HookPatched {
                tool_use_id,
                event,
                owner,
                change,
            } => ServerEvent::HookPatched {
                tool_use_id,
                event,
                owner,
                change,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rb_schema::transcript::{ContentBlock, Role};

    fn round_trip_server(ev: &ServerEvent) -> ServerEvent {
        let json = serde_json::to_string(ev).expect("serialize");
        serde_json::from_str(&json).expect("deserialize")
    }

    // Helper that builds a minimal TranscriptMessage without touching the clock
    // or UUID (we compare field-by-field where needed).
    fn make_msg(role: Role, text: &str) -> TranscriptMessage {
        TranscriptMessage {
            id: "test-id".to_string(),
            role,
            content: vec![ContentBlock::Text {
                text: text.to_string(),
            }],
            created_at: 0,
        }
    }

    #[test]
    fn tool_output_delta_leaves_out_a_zero_skip_count() {
        let event = ServerEvent::ToolOutputDelta {
            tool_use_id: "t".into(),
            text: "hi".into(),
            skipped_bytes: 0,
        };
        let json = serde_json::to_value(&event).expect("serialize");
        assert!(
            json["ToolOutputDelta"].get("skipped_bytes").is_none(),
            "{json}"
        );
        let back: ServerEvent = serde_json::from_value(json).expect("deserialize");
        assert!(matches!(
            back,
            ServerEvent::ToolOutputDelta {
                skipped_bytes: 0,
                ..
            }
        ));
    }

    #[test]
    fn server_session_opened_without_provider_model_round_trip() {
        let ev = ServerEvent::SessionOpened {
            session_id: "sid".to_string(),
            messages: vec![make_msg(Role::User, "hi")],
            earlier: 0,
            permission_mode: "regular".to_string(),
            mode_stamp: None,
            usage_total: Usage::default(),
            last_context_tokens: 42,
            session_cost: None,
            working_dir: Some("/home/user".to_string()),
            provider: None,
            model: None,
            reasoning_effort: None,
            context_window: None,
            config_paths: vec![],
            plugins: None,
            project: None,
        };
        let json = serde_json::to_string(&ev).unwrap();
        // Absent optional fields should still deserialize.
        let rt = round_trip_server(&ev);
        let json2 = serde_json::to_string(&rt).unwrap();
        assert_eq!(json, json2);
    }

    #[test]
    fn server_version_info_accepts_old_daemon_payload() {
        // A daemon predating the activity fields sends only `version`;
        // the fields must default to None instead of failing to parse.
        let json = r#"{"VersionInfo":{"version":"0.1.0"}}"#;
        let ev: ServerEvent = serde_json::from_str(json).unwrap();
        match ev {
            ServerEvent::VersionInfo {
                version,
                active_turns,
                attached_clients,
                protocol,
                default_provider,
                default_model,
                login_required,
            } => {
                assert_eq!(version, "0.1.0");
                assert_eq!(active_turns, None);
                assert_eq!(attached_clients, None);
                assert_eq!(protocol, None);
                assert_eq!(default_provider, None);
                assert_eq!(default_model, None);
                assert_eq!(login_required, None);
            }
            other => panic!("expected VersionInfo, got {other:?}"),
        }
    }

    #[test]
    fn compaction_block_and_events_round_trip() {
        let message = TranscriptMessage {
            id: "m1".to_string(),
            role: Role::System,
            content: vec![ContentBlock::Compaction {
                summary: "goal: ship it".to_string(),
                trigger: CompactionTrigger::Auto,
                first_kept_id: Some("m0".to_string()),
                tokens_before: 150_000,
                tokens_after: 20_000,
                summarized_messages: 42,
                files_read: vec!["src/a.rs".to_string()],
                files_modified: vec![],
                model: "glm-4.7".to_string(),
                preserve: std::collections::BTreeMap::new(),
            }],
            created_at: 1,
        };
        let json = serde_json::to_string(&message).unwrap();
        assert!(json.contains(r#""type":"compaction""#), "{json}");
        assert!(
            !json.contains("preserve"),
            "an empty map stays off the wire"
        );
        assert!(json.contains(r#""trigger":"auto""#), "{json}");
        assert!(
            !json.contains("files_modified"),
            "empty lists stay off the wire"
        );
        let back: TranscriptMessage = serde_json::from_str(&json).unwrap();
        assert_eq!(json, serde_json::to_string(&back).unwrap());

        for ev in [
            ServerEvent::CompactionStarted {
                trigger: CompactionTrigger::Manual,
            },
            ServerEvent::CompactionFinished {
                trigger: CompactionTrigger::Overflow,
                message,
                last_context_tokens: 20_000,
            },
            ServerEvent::CompactionFailed {
                trigger: CompactionTrigger::Auto,
                error: "boom".to_string(),
            },
        ] {
            let json = serde_json::to_string(&ev).unwrap();
            let rt = round_trip_server(&ev);
            assert_eq!(json, serde_json::to_string(&rt).unwrap());
        }
    }
}
