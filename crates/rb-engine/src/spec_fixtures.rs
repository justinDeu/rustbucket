//! Fixtures behind `rustbucket plugin test`'s spec runner: a config on a directory of
//! its own and a hook that records what it is told. They compile in every
//! build because the runner ships. `testing` re-exports them for the tests.

use super::*;
use rb_agent::hooks::{Hooks, RequestDraft};
use rb_schema::hook::*;
use std::sync::Mutex as StdMutex;

pub use rb_script::spec_fixtures::{fake_config_in, store_env_key};

/// What [`RecordingHooks`] answers, per event. An unset answer is the
/// event's default.
#[derive(Default)]
pub struct HookScript {
    pub prompt: Option<PromptSubmitResult>,
    pub check: Option<ToolCheckVerdict>,
    pub call: Option<ToolVerdict>,
    pub patch: Option<ToolResultPatch>,
    pub spawn: Option<SpawnVerdict>,
    pub approval: Option<ApprovalVerdict>,
    /// One directive for each `turn.complete`, the first call taking the
    /// first. Once they run out the answer is none.
    pub end: std::collections::VecDeque<TurnEndDirective>,
    pub compact: Option<CompactReply>,
}

/// A Rust hook that records every event it is told, as `(event name,
/// context as JSON)`, and answers from its [`HookScript`].
#[derive(Default)]
pub struct RecordingHooks {
    events: StdMutex<Vec<(String, serde_json::Value)>>,
    pub script: StdMutex<HookScript>,
}

impl RecordingHooks {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// A recorder with the answers `script` gives.
    pub fn answering(script: HookScript) -> Arc<Self> {
        Arc::new(Self {
            events: StdMutex::new(Vec::new()),
            script: StdMutex::new(script),
        })
    }

    /// Every event so far, oldest first.
    pub fn events(&self) -> Vec<(String, serde_json::Value)> {
        self.events.lock().unwrap().clone()
    }

    /// The names of the events so far, oldest first.
    pub fn names(&self) -> Vec<String> {
        self.events().into_iter().map(|(name, _)| name).collect()
    }

    /// The contexts of the events named `name`.
    pub fn of(&self, name: &str) -> Vec<serde_json::Value> {
        self.events()
            .into_iter()
            .filter(|(event, _)| event == name)
            .map(|(_, ctx)| ctx)
            .collect()
    }

    fn note(&self, event: HookEvent, ctx: &impl serde::Serialize) {
        self.events.lock().unwrap().push((
            event.name().to_string(),
            serde_json::to_value(ctx).unwrap_or_default(),
        ));
    }
}

#[async_trait::async_trait]
impl Hooks for RecordingHooks {
    async fn session_start(&self, ctx: &SessionStartCtx) {
        self.note(HookEvent::SessionStart, ctx);
    }
    async fn session_end(&self, ctx: &SessionEndCtx) {
        self.note(HookEvent::SessionEnd, ctx);
    }
    async fn prompt_submit(&self, ctx: &PromptSubmitCtx) -> PromptSubmitResult {
        self.note(HookEvent::PromptSubmit, ctx);
        self.script
            .lock()
            .unwrap()
            .prompt
            .clone()
            .unwrap_or_default()
    }
    async fn turn_start(&self, ctx: &TurnStartCtx) {
        self.note(HookEvent::TurnStart, ctx);
    }
    async fn turn_step(&self, ctx: &TurnStepCtx) {
        self.note(HookEvent::TurnStep, ctx);
    }
    async fn tool_check(&self, ctx: &ToolCheckCtx) -> ToolCheckVerdict {
        self.note(HookEvent::ToolCheck, ctx);
        self.script
            .lock()
            .unwrap()
            .check
            .clone()
            .unwrap_or_default()
    }
    async fn tool_call(&self, ctx: &ToolRunCtx) -> ToolVerdict {
        self.note(HookEvent::ToolCall, ctx);
        self.script.lock().unwrap().call.clone().unwrap_or_default()
    }
    async fn tool_result(&self, ctx: &ToolResultCtx) -> ToolResultPatch {
        self.note(HookEvent::ToolResult, ctx);
        self.script
            .lock()
            .unwrap()
            .patch
            .clone()
            .unwrap_or_default()
    }
    async fn agent_spawn(&self, ctx: &SpawnCtx) -> SpawnVerdict {
        self.note(HookEvent::AgentSpawn, ctx);
        self.script
            .lock()
            .unwrap()
            .spawn
            .clone()
            .unwrap_or_default()
    }
    async fn agent_finish(&self, ctx: &AgentFinishCtx) {
        self.note(HookEvent::AgentFinish, ctx);
    }
    async fn approval_requested(&self, ctx: &ApprovalRequestCtx) -> ApprovalVerdict {
        self.note(HookEvent::ApprovalRequested, ctx);
        self.script
            .lock()
            .unwrap()
            .approval
            .clone()
            .unwrap_or_default()
    }
    async fn approval_resolved(&self, ctx: &ApprovalResolvedCtx) {
        self.note(HookEvent::ApprovalResolved, ctx);
    }
    async fn turn_complete(&self, ctx: &TurnEndCtx) -> TurnEndDirective {
        self.note(HookEvent::TurnComplete, ctx);
        self.script
            .lock()
            .unwrap()
            .end
            .pop_front()
            .unwrap_or_default()
    }
    async fn provider_request(&self, _draft: &mut RequestDraft<'_>) {}
    async fn compact_before(&self, ctx: &CompactCtx) -> CompactReply {
        self.note(HookEvent::CompactBefore, ctx);
        self.script
            .lock()
            .unwrap()
            .compact
            .clone()
            .unwrap_or_default()
    }
    async fn compact_after(&self, ctx: &CompactAfterCtx) {
        self.note(HookEvent::CompactAfter, ctx);
    }
    async fn mode_changed(&self, ctx: &ModeChangedCtx) {
        self.note(HookEvent::ModeChanged, ctx);
    }
    async fn model_changed(&self, ctx: &ModelChangedCtx) {
        self.note(HookEvent::ModelChanged, ctx);
    }
    async fn roots_changed(&self, ctx: &RootsChangedCtx) {
        self.note(HookEvent::RootsChanged, ctx);
    }
    async fn message_added(&self, ctx: &MessageAddedCtx) {
        self.note(HookEvent::MessageAdded, ctx);
    }
    async fn usage_updated(&self, ctx: &UsageUpdatedCtx) {
        self.note(HookEvent::UsageUpdated, ctx);
    }
    async fn turn_error(&self, ctx: &TurnErrorCtx) {
        self.note(HookEvent::TurnError, ctx);
    }
}
