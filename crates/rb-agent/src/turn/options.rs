//! What a caller hands one turn: the setup, the input, the options and the
//! event sink; and what the turn hands back.

use super::edit::EditedInput;
use crate::agents::AgentDefinition;
use crate::context::ContextPolicy;
use crate::hooks::{Hooks, NoHooks};
use crate::host::{PendingApproval, ProviderHandle};
use crate::images::ImagePolicy;
use crate::inject::{InjectQueue, InjectSettings};
use crate::prompt::SessionPrompt;
use rb_providers::{ModelCaps, OutputLimit, ReasoningEffort, StopReason};
use rb_schema::approval::{BatchApprovalItem, HeldToolInfo};
use rb_schema::event::TurnEvent;
use rb_schema::hook::TurnOrigin;
use rb_schema::usage::ModelPricing;
use rb_tools::scope::ScopeNeed;
use rb_tools::{ToolGate, ToolSet, ToolState};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::mpsc::UnboundedSender;
use tokio_util::sync::CancellationToken;

/// An approval request built while a batch is classified, returned as
/// [`TurnOutcome::AwaitingApproval`] once the rest of the batch is answered.
pub(super) struct ApprovalRequest {
    pub(super) asks: Vec<AskCall>,
    pub(super) held: Vec<HeldCall>,
}
/// Where a turn sends its events: the loop, the tool executor and
/// compaction. Built from the sender of a channel whose event type a
/// [`TurnEvent`] converts into, such as `TurnEvent` itself or the wire's
/// `ServerEvent`. The conversion runs inside `send`, so the events reach the
/// channel in the order they were sent, among whatever else the host sends
/// on it. A send to a closed channel is dropped, as nobody is listening.
///
/// A sink may also carry the turn's hooks ([`EventSink::with_hooks`]). Every
/// place that commits a message to the transcript already holds the sink, so
/// it is where they find the hooks to tell.
#[derive(Clone)]
pub struct EventSink {
    send: Arc<dyn Fn(TurnEvent) + Send + Sync>,
    hooks: Option<Arc<dyn Hooks>>,
}

impl EventSink {
    pub fn send(&self, event: TurnEvent) {
        (self.send)(event);
    }

    /// This sink, carrying `hooks`.
    pub fn with_hooks(mut self, hooks: Arc<dyn Hooks>) -> Self {
        self.hooks = Some(hooks);
        self
    }

    /// The hooks of the turn the sink belongs to, or hooks that do nothing.
    pub fn hooks(&self) -> &dyn Hooks {
        match &self.hooks {
            Some(hooks) => hooks.as_ref(),
            None => &NoHooks,
        }
    }
}

impl<E: From<TurnEvent> + Send + 'static> From<UnboundedSender<E>> for EventSink {
    fn from(sender: UnboundedSender<E>) -> Self {
        Self {
            send: Arc::new(move |event| {
                let _ = sender.send(event.into());
            }),
            hooks: None,
        }
    }
}

/// Everything one turn runs against: the provider, the tools and their
/// policy, the session's prompt and hooks, the model and its limits, and how
/// the transcript becomes the request.
#[derive(Clone)]
pub struct TurnSetup {
    pub provider: ProviderHandle,
    /// The session's tool snapshot, the tools its host serves for it (such as
    /// spawning agents) included.
    pub tools: ToolSet,
    /// The session's tool state: its read cache and loaded skills, and what
    /// else the host keeps for its tools. Every call of the turn gets a
    /// clone.
    pub state: ToolState,
    /// Judges every tool call before it runs.
    pub gate: Arc<dyn ToolGate>,
    /// What a call the gate would ask about does.
    pub ask: AskPolicy,
    /// The session's hooks, fired at the turn's start and end, around every
    /// tool call, at compaction and when messages are committed.
    pub hooks: Arc<dyn Hooks>,
    /// The session's system prompt, assembled on the first request and
    /// replayed byte for byte afterwards so the provider's prompt cache
    /// keeps hitting. The host passes the handle it holds for the session.
    pub prompt: Arc<SessionPrompt>,
    pub model: ModelParams,
    /// The permission mode the gate judges calls in.
    pub mode: String,
    /// Live session mode, when the host allows changing it during a turn.
    /// Without this, the turn uses its original mode.
    pub live_mode: Option<Arc<dyn Fn() -> String + Send + Sync>>,
    /// Tracks parent-policy changes even when a child's displayed mode stays
    /// the same (two modes may rank equally yet contain different rules).
    /// The key names the policy in effect, never the owner's input: a steer
    /// changes what the owner wants, not what the rules allow, so it must
    /// not refuse calls no reviewer judged.
    pub live_policy_key: Option<Arc<dyn Fn() -> String + Send + Sync>>,
    /// The session queue's authority revision, when the host tracks one.
    /// Every owner-admitted or edited input advances it. Only a review
    /// verdict records it ([`crate::auto::ReviewedCall`]): a steer defers
    /// the call it reviewed, and refuses nothing else.
    pub live_auth_revision: Option<Arc<dyn Fn() -> u64 + Send + Sync>>,
    pub cwd: PathBuf,
    /// The session this turn runs for.
    pub session_id: String,
    pub limits: TurnLimits,
    /// What the loop puts in front of the model from the stored transcript,
    /// and when it compacts.
    pub context: Arc<dyn ContextPolicy>,
    /// When set, this is a child agent run. The agent's prompt takes the
    /// place of the base system prompt.
    pub active_agent: Option<AgentDefinition>,
    /// Cancels the turn. The loop polls it between tool calls and selects on
    /// it while streaming, and a running tool is handed the same token, so a
    /// cancel stops the turn promptly and leaves every `tool_use` answered.
    pub cancel: CancellationToken,
}

/// The model a turn talks to and what each response may use and costs.
#[derive(Clone, Debug, Default)]
pub struct ModelParams {
    /// The provider's name, for the per-model totals of the session.
    pub provider: String,
    pub model: String,
    /// Output-token budget for the model, resolved by the host from the
    /// model registry and the config. The `Default` value sets no limit and
    /// leaves the choice to the provider driver.
    pub output_limit: OutputLimit,
    /// Reasoning effort when neither the session nor the active agent
    /// definition names one: the config default.
    pub reasoning_effort: ReasoningEffort,
    /// How the user's Lua bounds the model's reasoning: the levels it takes,
    /// the level it starts at and whether it thinks at all. It sits between
    /// the request's effort and the driver, which then maps the result onto
    /// its API.
    pub effort_policy: Option<rb_providers::models::overrides::EffortPolicy>,
    /// What the model costs, to book each response against the session. The
    /// `Default` value is an unknown price.
    pub pricing: ModelPricing,
    /// Whether the model reads images, and what its provider takes of them.
    /// The `Default` value assumes vision and the usual limits.
    pub images: ImagePolicy,
}

impl TurnSetup {
    pub fn current_mode(&self) -> String {
        self.live_mode
            .as_ref()
            .map_or_else(|| self.mode.clone(), |get| get())
    }

    pub fn policy_key(&self) -> String {
        self.live_policy_key
            .as_ref()
            .map_or_else(|| self.current_mode(), |get| get())
    }

    /// The authority revision the host reports right now, for a review
    /// verdict's freshness check. `None` when the host tracks none.
    pub fn auth_revision(&self) -> Option<u64> {
        self.live_auth_revision.as_ref().map(|get| get())
    }
}

impl ModelParams {
    /// `model` with no output limit, the default reasoning effort and an
    /// unknown price.
    pub fn new(model: &str) -> Self {
        Self {
            model: model.to_string(),
            ..Self::default()
        }
    }
}

/// Limits on one turn. `Default` sets none.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TurnLimits {
    /// Maximum assistant responses. A single response can issue several
    /// tool calls. Retries and context compaction are outside the count.
    pub max_turns: Option<u32>,
}

/// How a turn starts.
#[derive(Clone, Debug, Default)]
pub enum TurnInput {
    /// The model answers the transcript as it stands.
    #[default]
    Continue,
    /// Approval continuation: the turn paused on these calls and they may
    /// now run (the ones the user approved, plus the auto-allowed calls held
    /// with them). The loop runs those of them still open in the last
    /// assistant message, in the order the model made them, before its first
    /// provider request.
    Approved {
        tool_use_ids: Vec<String>,
        /// Auto-allowed calls held with the ask have no explicit user approval.
        /// They may run only if the mode that allowed them still holds.
        held: Vec<HeldCall>,
        held_policy_key: Option<String>,
        /// For each approved call, the directories outside the workspace the
        /// permission layer settled for it, by tool use id. The call gets
        /// those and no others. A call with no entry settled none.
        settled: HashMap<String, Vec<ScopeNeed>>,
        /// For each call whose input the user edited at the approval, by
        /// tool use id, the edit. The call runs with the edited input and
        /// its result tells the model so. The transcript keeps the call as
        /// the model made it.
        edited: HashMap<String, EditedInput>,
        /// End the turn once these calls have run, without another request:
        /// one of them settled that the work goes on elsewhere, as a plan
        /// approved for a fresh session does. The turn completes with
        /// [`HANDOFF_STOP`].
        end_turn: bool,
    },
    /// A harness wake opens with these turn-local notes and any queued
    /// notes. With nothing to deliver, the turn ends without a request.
    Wake(Vec<rb_schema::hook::Note>),
}

/// The stop reason of a turn that ended after its approved calls because one
/// of them handed the work to another session. A `turn.complete` hook cannot
/// keep such a turn going.
pub const HANDOFF_STOP: &str = "handoff";

/// The stop reason of a turn a tool call ended after its batch of results was
/// recorded ([`rb_tools::ToolOutput::stop_turn`], `submit_result`). A
/// `turn.complete` hook cannot keep such a turn going.
pub const TOOL_STOP: &str = "tool_stop";

/// The stop reason of a turn parked on a call ([`rb_tools::ToolOutput::park`]):
/// it waits for the host to write the call's result and continue it. A
/// `turn.complete` hook cannot keep such a turn going.
pub const PARK_STOP: &str = "parked";

/// How a turn ended.
#[derive(Debug)]
pub enum TurnOutcome {
    /// The model stopped calling tools, or the turn reached its
    /// `max_turns` (`StopReason::Other("max_turns")`).
    Completed {
        stop_reason: StopReason,
    },
    Cancelled,
    /// The turn paused: `asks` wait for the user, and `held` are the calls
    /// the policy allowed that run with the batch once it is approved.
    AwaitingApproval {
        asks: Vec<AskCall>,
        held: Vec<HeldCall>,
    },
}

/// A tool call that waits for the user's answer: the item the client shows,
/// and what the host keeps until the answer comes.
#[derive(Clone, Debug)]
pub struct AskCall {
    pub item: BatchApprovalItem,
    pub pending: PendingApproval,
}

/// A call the policy allowed, held until its batch is answered.
#[derive(Clone, Debug)]
pub struct HeldCall {
    pub info: HeldToolInfo,
    pub policy_key: String,
    /// Review evidence must survive the pause: a held call is not human-approved.
    pub reviewed: Option<crate::auto::ReviewedCall>,
    /// Directories outside the workspace the policy allowed for this call.
    pub settled: Vec<ScopeNeed>,
    /// The gate proved the shell line read-only: repo programs stay off
    /// when the batch is answered and the call runs.
    pub repo_programs_off: bool,
}

/// What a tool call the gate would ask about does. `Default` is the
/// interactive session: asks wait for an answer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AskPolicy {
    /// The turn pauses and returns [`TurnOutcome::AwaitingApproval`].
    #[default]
    Pause,
    /// The call is denied with a message saying no one can answer. The
    /// model sees the denial and carries on. A non-interactive client sets
    /// this.
    Deny,
    /// The call runs as if the gate had allowed it, with the directories an
    /// approval would open.
    Allow,
}

/// Host-owned durable transcript barrier before a provider request.
#[async_trait::async_trait]
pub trait RequestGuard: Send + Sync {
    async fn before_request(
        &self,
        session: &mut crate::session::SessionRecord,
        store: &dyn crate::session::SessionLog,
    ) -> anyhow::Result<()>;
}

/// What else the host plumbs through `run_turn_with_options`. `Default` is a
/// regular top-level user session.
#[derive(Clone, Default)]
pub struct RunTurnOptions {
    /// A child shares one completed-answer count across its approval
    /// continuations, compactions, steering messages and queued follow-ups.
    /// Top-level sessions count answers since the last user message.
    pub run_turns: Option<std::sync::Arc<std::sync::atomic::AtomicU32>>,
    pub request_guard: Option<std::sync::Arc<dyn RequestGuard>>,
    /// Stop only between provider requests, after all dispatched tools
    /// returned: a daemon that shuts down ends its turns there.
    pub boundary_stop: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    /// A resumable host pause. Consulted only between complete batches.
    /// Unlike shutdown it cannot refuse individual tools in a running batch.
    pub pause_before_request: Option<std::sync::Arc<dyn Fn() -> bool + Send + Sync>>,
    /// The injection seam: where the turn takes queued notes from and the
    /// limits of the delivery point.
    pub inject: InjectOptions,
    /// Restricts which named tools are exposed to the model in this
    /// run. `None` means "all tools in the registry".
    pub visible_tools: Option<Vec<String>>,
    /// Cap on tool output chars kept verbatim in the transcript; see
    /// `AppConfig::max_tool_result_chars` in the engine. Zero (the
    /// `Default` value) disables the cap — tests and any caller that
    /// doesn't set this get pre-#99, uncapped behavior.
    pub max_tool_result_chars: usize,
    /// The session's own directory for oversized tool output, one file per
    /// `tool_use_id`, and for its background jobs' logs in `jobs/`. Only
    /// consulted when `max_tool_result_chars > 0`, and by jobs.
    pub tool_output_dir: PathBuf,
    /// What hooks are told about this turn.
    pub turn: TurnMeta,
    /// The session's blob directory, where the images of tool results are
    /// stored and the images of the history are read from. `None` keeps no
    /// images: a result's pictures are reported as not attached.
    pub blob_dir: Option<PathBuf>,
    /// What turns the images of tool results into what the provider takes:
    /// the engine's, which runs the decoder in a process of its own. `None`
    /// refuses every image.
    pub image_converter: Option<std::sync::Arc<dyn crate::images::ImageConverter>>,
    /// Review denials in this turn, shared across its tool batches.
    pub auto_budget: std::sync::Arc<std::sync::Mutex<AutoBudget>>,
}

/// Auto review stops at the configured denial limits, counted per run. The
/// provider's health is the session's ([`crate::auto::AutoCircuit`]).
#[derive(Debug, Default)]
pub struct AutoBudget {
    pub consecutive: u32,
    pub total: u32,
    /// This run has told the status line the provider circuit is open.
    pub circuit_told_open: bool,
}

impl AutoBudget {
    pub fn exhausted(&self, config: &rb_schema::auto_review::AutoReviewConfig) -> bool {
        self.consecutive >= config.max_consecutive_denials || self.total >= config.max_total_denials
    }
}

/// What a turn is, for its hooks: its id, what started it, and how often a
/// `turn.complete` hook may keep it going.
#[derive(Clone, Debug)]
pub struct TurnMeta {
    pub turn_id: String,
    pub origin: TurnOrigin,
    /// The scheduler observes a natural end only after any in-turn
    /// continuations. An approval can restore a different original trigger.
    pub normal_end: Arc<std::sync::OnceLock<TurnOrigin>>,
    /// Most times `turn.complete` hooks may ask for another round in one
    /// call of the loop. Zero ignores such requests.
    pub max_continuations: u32,
}

/// How often a `turn.complete` hook may keep a turn going, unless the host
/// says otherwise.
pub const DEFAULT_MAX_CONTINUATIONS: u32 = 3;

impl Default for TurnMeta {
    fn default() -> Self {
        Self {
            turn_id: uuid::Uuid::new_v4().to_string(),
            origin: TurnOrigin::default(),
            normal_end: Default::default(),
            max_continuations: DEFAULT_MAX_CONTINUATIONS,
        }
    }
}

/// What the delivery point of a turn works with besides the hooks.
#[derive(Clone, Debug, Default)]
pub struct InjectOptions {
    /// The session's queue of notes. Every provider request takes what is
    /// in it. `None` for a run nobody queues notes for.
    pub queue: Option<InjectQueue>,
    pub settings: InjectSettings,
    /// The provider's name, for `context.inject` hooks.
    pub provider: String,
    /// What the model accepts, from the catalog. `None` for a model the
    /// catalog does not know.
    pub caps: Option<ModelCaps>,
    /// The session was loaded from disk and this is its first turn since:
    /// the first request's notes are collected with `InjectReason::Resume`.
    pub resumed: bool,
    /// Messages the user sent while the turn runs. The delivery point of
    /// every request takes the ones that join the turn. `None` for a run
    /// nobody types into, such as a child agent's.
    pub steer: Option<std::sync::Arc<dyn crate::inject::SteerQueue>>,
    /// The date `context.inject` hooks are told, `YYYY-MM-DD`, in place of
    /// the machine's. For tests that need the day to change.
    pub date: Option<String>,
}
