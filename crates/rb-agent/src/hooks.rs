//! Hooks: what the turn loop, the tool executor and compaction tell a host,
//! and what the host may answer.
//!
//! The loop knows only the [`Hooks`] trait. The daemon passes a [`HookBus`]
//! of its producers: Rust hooks, command hooks, and the
//! session's Lua handlers. A host that wants no hooks passes [`NoHooks`].
//!
//! Every method has a default that does nothing, so a host overrides only
//! the events it cares about. The methods cannot fail: an implementation
//! that runs something fallible, such as a script, decides what a failure
//! means. By convention an ordinary hook fails open and logs, and a hook
//! registered with `guard` fails closed, as a deny or a block.
//!
//! Passive events (`session_start`, `turn_step`, `message_added` and the
//! like) return nothing. An implementation may run them off the turn path.
//! [`Hooks::settle`] waits for those it has queued.

use crate::session::SessionRecord;
use async_trait::async_trait;
use rb_providers::{ProviderMessage, ProviderRequest, SystemBlock};
use rb_schema::hook::*;
use rb_schema::transcript::{ContentBlock, Role, TranscriptMessage};
use std::collections::HashSet;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// The request a `provider_request` hook may add to. Hooks can append and
/// cannot remove or reorder, so the cached prefix of the request stays as the
/// loop built it. Rust only: scripts never see the request.
pub struct RequestDraft<'a> {
    request: &'a mut ProviderRequest,
}

impl<'a> RequestDraft<'a> {
    pub fn new(request: &'a mut ProviderRequest) -> Self {
        Self { request }
    }

    /// The request as it stands.
    pub fn request(&self) -> &ProviderRequest {
        self.request
    }

    /// Add a system block after the ones already there. It is not cached:
    /// text that may change between requests must not sit in the prefix.
    pub fn append_system(&mut self, text: impl Into<String>) {
        self.request.system.push(SystemBlock {
            text: text.into(),
            cache: false,
        });
    }

    /// Add a user message at the end of the conversation.
    pub fn append_user_text(&mut self, text: impl Into<String>) {
        self.request.messages.push(ProviderMessage {
            role: Role::User,
            content: vec![ContentBlock::Text { text: text.into() }],
        });
    }
}

#[async_trait]
pub trait Hooks: Send + Sync {
    /// A session opened, resumed, reloaded or started as a child.
    async fn session_start(&self, _ctx: &SessionStartCtx) {}

    async fn session_end(&self, _ctx: &SessionEndCtx) {}

    /// User input is accepted and not yet stored.
    async fn prompt_submit(&self, _ctx: &PromptSubmitCtx) -> PromptSubmitResult {
        PromptSubmitResult::Pass
    }

    async fn turn_start(&self, _ctx: &TurnStartCtx) {}

    /// A turn of `session_id` runs from here until the matching
    /// [`turn_closed`](Self::turn_closed), and `cancel` is how it is
    /// cancelled. It is no event: no handler hears it. A host whose handlers
    /// live in the turn ties them to `cancel`, so Ctrl-C reaches the ones in
    /// flight. [`TurnScope`] makes the pair.
    fn turn_opened(&self, _session_id: &str, _cancel: &CancellationToken) {}

    /// The turn [`turn_opened`](Self::turn_opened) began is over, after its
    /// last `turn.complete`.
    fn turn_closed(&self, _session_id: &str) {}

    /// A provider response finished and its tools are about to run.
    async fn turn_step(&self, _ctx: &TurnStepCtx) {}

    /// The permission engine decided a call. A hook can only tighten it.
    async fn tool_check(&self, _ctx: &ToolCheckCtx) -> ToolCheckVerdict {
        ToolCheckVerdict::Keep
    }

    /// A call may run: the gate allowed it or the user approved it.
    async fn tool_call(&self, _ctx: &ToolRunCtx) -> ToolVerdict {
        ToolVerdict::Proceed
    }

    /// [`Hooks::tool_call`], with what each hook changed: a rewritten input
    /// or a supplied result, under the hook's id. A bus returns every
    /// producer's marks; anything else marks its own change with
    /// [`Hooks::hook_id`].
    async fn tool_call_marked(&self, ctx: &ToolRunCtx) -> (ToolVerdict, Vec<PatchMark>) {
        let verdict = self.tool_call(ctx).await;
        let change = match &verdict {
            ToolVerdict::Rewrite { .. } => Some(PatchChange::Input),
            ToolVerdict::Replace { .. } => Some(PatchChange::Result),
            ToolVerdict::Proceed | ToolVerdict::Deny { .. } => None,
        };
        let marks = change
            .map(|change| PatchMark {
                owner: self.hook_id(),
                change,
            })
            .into_iter()
            .collect();
        (verdict, marks)
    }

    /// A call ran and its output was capped.
    async fn tool_result(&self, _ctx: &ToolResultCtx) -> ToolResultPatch {
        ToolResultPatch::default()
    }

    /// A child agent is about to start.
    async fn agent_spawn(&self, _ctx: &SpawnCtx) -> SpawnVerdict {
        SpawnVerdict::Proceed
    }

    async fn agent_finish(&self, _ctx: &AgentFinishCtx) {}

    /// An approval request is about to reach the clients.
    async fn approval_requested(&self, _ctx: &ApprovalRequestCtx) -> ApprovalVerdict {
        ApprovalVerdict::Pass
    }

    async fn approval_resolved(&self, _ctx: &ApprovalResolvedCtx) {}

    /// A turn ended, on any path.
    async fn turn_complete(&self, _ctx: &TurnEndCtx) -> TurnEndDirective {
        TurnEndDirective::None
    }

    /// The request is built and about to go out. Rust only.
    async fn provider_request(&self, _draft: &mut RequestDraft<'_>) {}

    async fn compact_before(&self, _ctx: &CompactCtx) -> CompactReply {
        CompactReply::default()
    }

    async fn compact_after(&self, _ctx: &CompactAfterCtx) {}

    async fn mode_changed(&self, _ctx: &ModeChangedCtx) {}

    async fn model_changed(&self, _ctx: &ModelChangedCtx) {}

    async fn roots_changed(&self, _ctx: &RootsChangedCtx) {}

    /// A transcript message was committed.
    async fn message_added(&self, _ctx: &MessageAddedCtx) {}

    async fn usage_updated(&self, _ctx: &UsageUpdatedCtx) {}

    /// A provider or loop error ended or retried a request.
    async fn turn_error(&self, _ctx: &TurnErrorCtx) {}

    /// A provider request is about to go out: the notes to put in front of
    /// the model with it. A note whose text equals the newest one with its
    /// key in the transcript produces nothing, so a hook may say the same
    /// state on every request and it reaches the model once.
    async fn context_inject(&self, _ctx: &InjectCtx) -> Vec<NoteSpec> {
        Vec::new()
    }

    /// The id a hook's changes are marked with: a script handler's own id,
    /// or its producer.
    fn hook_id(&self) -> String {
        self.note_source()
    }

    /// The hooks in `owners` changed one call. A host may say so once per
    /// pair: two hooks working on one call can undo each other.
    fn patched_by(&self, _tool_use_id: &str, _owners: &[String]) {}

    /// Who produces the notes [`Hooks::context_inject`] returns: `core` for
    /// the harness, `host` for a Rust host, `user` or `project` for scripts
    /// and command hooks, `plugin:<name>` for a plugin. It decides the
    /// prefix of the notes' keys and their place in the order.
    fn note_source(&self) -> String {
        "host".to_string()
    }

    /// The notes for a request with their producer. A bus of producers
    /// returns each producer's own; anything else names itself with
    /// [`Hooks::note_source`].
    async fn inject_notes(&self, ctx: &InjectCtx) -> Vec<Note> {
        let specs = self.context_inject(ctx).await;
        if specs.is_empty() {
            return Vec::new();
        }
        let source = self.note_source();
        specs
            .into_iter()
            .map(|spec| Note::from_source(&source, spec))
            .collect()
    }

    /// Whether any handler listens for `event`. A caller that must build an
    /// expensive context skips it when none does. The default is yes, so a
    /// host that overrides a method need not say so; [`NoHooks`] says no.
    fn wants(&self, _event: HookEvent) -> bool {
        true
    }

    /// Wait until the passive handlers queued so far have run. A host calls
    /// it before it drops what the handlers use, and a test calls it before
    /// it asserts on what they did.
    async fn settle(&self) {}
}

/// A turn's life, told to the hooks: [`Hooks::turn_opened`] when it is
/// made and [`Hooks::turn_closed`] when it drops, however the turn ends.
pub struct TurnScope {
    hooks: Arc<dyn Hooks>,
    session_id: String,
}

impl TurnScope {
    pub fn open(hooks: Arc<dyn Hooks>, session_id: &str, cancel: &CancellationToken) -> Self {
        hooks.turn_opened(session_id, cancel);
        Self {
            hooks,
            session_id: session_id.to_string(),
        }
    }
}

impl Drop for TurnScope {
    fn drop(&mut self) {
        self.hooks.turn_closed(&self.session_id);
    }
}

/// Hooks that do nothing.
pub struct NoHooks;

#[async_trait]
impl Hooks for NoHooks {
    fn wants(&self, _event: HookEvent) -> bool {
        false
    }
}

/// Tell the hooks that `message`, just committed to `session`, was added. A
/// host that commits a message of its own calls this, so the hooks see every
/// message of the transcript. Does nothing when no hook listens.
pub async fn notify_added(hooks: &dyn Hooks, session: &SessionRecord, message: &TranscriptMessage) {
    if !hooks.wants(HookEvent::MessageAdded) {
        return;
    }
    let Some(index) = session.messages.iter().rposition(|m| m.id == message.id) else {
        return;
    };
    hooks
        .message_added(&MessageAddedCtx {
            session_id: session.id.clone(),
            index,
            message: message.clone(),
        })
        .await;
}

/// Several producers of hooks, in the order they run: Rust hooks, then
/// command hooks, then scripts. Implements [`Hooks`] with one merge rule per
/// event:
///
/// - `tool_check`: the most restrictive verdict wins.
/// - `tool_call`: the first deny or synthetic result wins and stops the
///   rest. Rewritten inputs chain: each hook sees the input the one before
///   it left.
/// - `tool_result`: patches chain, and each hook sees the result as patched.
/// - `prompt_submit`, `agent_spawn`, `approval_requested`: the first refusal
///   wins and stops the rest.
/// - `turn_complete`: the first `Continue` wins.
/// - `compact_before`: a skip beats a summary, a summary beats instructions,
///   the first summary wins and instructions join in order. Preserved keys
///   all count, and the first hook to set a key keeps it.
/// - `context_inject`: every producer's notes, each under its own name, in
///   the order of the producers.
/// - The passive events reach every producer.
pub struct HookBus {
    hooks: Vec<Arc<dyn Hooks>>,
    /// Pairs of hooks already reported for changing one call.
    warned: std::sync::Mutex<HashSet<(String, String)>>,
}

impl Default for HookBus {
    fn default() -> Self {
        Self::new(Vec::new())
    }
}

/// Characters each hook may append to one tool result. Over it the text is
/// cut at a line and says so.
pub const MAX_APPEND_CHARS: usize = 2_000;

/// What a hook appends to a tool result, as the model reads it: on a line
/// of its own after the output, opened with whose it is (`[user] `,
/// `[project] `, `[plugin:<name>] `), at most [`MAX_APPEND_CHARS`] long. Text
/// a hook appends could otherwise pass for the tool's own output.
pub fn frame_append(source: &str, text: &str) -> String {
    let text = text.trim_end();
    let total = text.chars().count();
    let body = if total <= MAX_APPEND_CHARS {
        text.to_string()
    } else {
        let head: String = text.chars().take(MAX_APPEND_CHARS).collect();
        let cut = head.rfind('\n').filter(|at| *at > 0).unwrap_or(head.len());
        format!(
            "{}\n[cut: the hook appended {total} characters]",
            &head[..cut]
        )
    };
    format!("[{source}] {body}")
}

/// What `patch`, from the hook `owner`, changed of what the model reads.
fn marks_of(patch: &ToolResultPatch, owner: &str) -> Vec<PatchMark> {
    [
        (patch.output.is_some(), PatchChange::Output),
        (patch.append.is_some(), PatchChange::Append),
        (patch.is_error.is_some(), PatchChange::IsError),
    ]
    .into_iter()
    .filter(|(changed, _)| *changed)
    .map(|(_, change)| PatchMark {
        owner: owner.to_string(),
        change,
    })
    .collect()
}

impl HookBus {
    pub fn new(hooks: Vec<Arc<dyn Hooks>>) -> Self {
        Self {
            hooks,
            warned: std::sync::Mutex::new(HashSet::new()),
        }
    }

    pub fn push(&mut self, hook: Arc<dyn Hooks>) {
        self.hooks.push(hook);
    }

    pub fn is_empty(&self) -> bool {
        self.hooks.is_empty()
    }
}

#[async_trait]
impl Hooks for HookBus {
    async fn session_start(&self, ctx: &SessionStartCtx) {
        for hook in &self.hooks {
            hook.session_start(ctx).await;
        }
    }

    async fn session_end(&self, ctx: &SessionEndCtx) {
        for hook in &self.hooks {
            hook.session_end(ctx).await;
        }
    }

    async fn prompt_submit(&self, ctx: &PromptSubmitCtx) -> PromptSubmitResult {
        for hook in &self.hooks {
            if let blocked @ PromptSubmitResult::Block { .. } = hook.prompt_submit(ctx).await {
                return blocked;
            }
        }
        PromptSubmitResult::Pass
    }

    async fn turn_start(&self, ctx: &TurnStartCtx) {
        for hook in &self.hooks {
            hook.turn_start(ctx).await;
        }
    }

    fn turn_opened(&self, session_id: &str, cancel: &CancellationToken) {
        for hook in &self.hooks {
            hook.turn_opened(session_id, cancel);
        }
    }

    fn turn_closed(&self, session_id: &str) {
        for hook in &self.hooks {
            hook.turn_closed(session_id);
        }
    }

    async fn turn_step(&self, ctx: &TurnStepCtx) {
        for hook in &self.hooks {
            hook.turn_step(ctx).await;
        }
    }

    async fn tool_check(&self, ctx: &ToolCheckCtx) -> ToolCheckVerdict {
        let mut verdict = ToolCheckVerdict::Keep;
        for hook in &self.hooks {
            verdict = verdict.stricter(hook.tool_check(ctx).await);
        }
        verdict
    }

    async fn tool_call(&self, ctx: &ToolRunCtx) -> ToolVerdict {
        self.tool_call_marked(ctx).await.0
    }

    async fn tool_call_marked(&self, ctx: &ToolRunCtx) -> (ToolVerdict, Vec<PatchMark>) {
        // Copied only when a hook rewrites the input.
        let mut ctx = std::borrow::Cow::Borrowed(ctx);
        let mut rewritten = None;
        let mut marks = Vec::new();
        for hook in &self.hooks {
            let (verdict, made) = hook.tool_call_marked(&ctx).await;
            marks.extend(made);
            match verdict {
                ToolVerdict::Proceed => {}
                ToolVerdict::Rewrite { input } => {
                    ctx.to_mut().call.input = input.clone();
                    rewritten = Some(input);
                }
                stop @ (ToolVerdict::Deny { .. } | ToolVerdict::Replace { .. }) => {
                    return (stop, marks);
                }
            }
        }
        let verdict = match rewritten {
            Some(input) => ToolVerdict::Rewrite { input },
            None => ToolVerdict::Proceed,
        };
        (verdict, marks)
    }

    async fn tool_result(&self, ctx: &ToolResultCtx) -> ToolResultPatch {
        // Copied, output and all, only when a hook patches the result.
        let mut ctx = std::borrow::Cow::Borrowed(ctx);
        let mut total = ToolResultPatch::default();
        for hook in &self.hooks {
            let mut patch = hook.tool_result(&ctx).await;
            if patch.is_empty() {
                continue;
            }
            // A single hook's patch: frame what it appends and mark what it
            // changed. A bus of hooks did both for its own already.
            if patch.marks.is_empty() {
                let owner = patch
                    .owners
                    .first()
                    .cloned()
                    .unwrap_or_else(|| hook.hook_id());
                if let Some(text) = patch.append.take() {
                    patch.append = Some(frame_append(&hook.note_source(), &text));
                }
                patch.marks = marks_of(&patch, &owner);
            }
            let (output, is_error) = patch.apply(&ctx.output, ctx.is_error);
            let ctx = ctx.to_mut();
            ctx.output = output;
            ctx.is_error = is_error;
            ctx.modified_by.extend(patch.owners.iter().cloned());
            total.chain(patch);
        }
        total
    }

    async fn agent_spawn(&self, ctx: &SpawnCtx) -> SpawnVerdict {
        for hook in &self.hooks {
            if let denied @ SpawnVerdict::Deny { .. } = hook.agent_spawn(ctx).await {
                return denied;
            }
        }
        SpawnVerdict::Proceed
    }

    async fn agent_finish(&self, ctx: &AgentFinishCtx) {
        for hook in &self.hooks {
            hook.agent_finish(ctx).await;
        }
    }

    async fn approval_requested(&self, ctx: &ApprovalRequestCtx) -> ApprovalVerdict {
        for hook in &self.hooks {
            if let denied @ ApprovalVerdict::Deny { .. } = hook.approval_requested(ctx).await {
                return denied;
            }
        }
        ApprovalVerdict::Pass
    }

    async fn approval_resolved(&self, ctx: &ApprovalResolvedCtx) {
        for hook in &self.hooks {
            hook.approval_resolved(ctx).await;
        }
    }

    async fn turn_complete(&self, ctx: &TurnEndCtx) -> TurnEndDirective {
        // Every hook sees the end of the turn, even after one asks to go on.
        let mut directive = TurnEndDirective::None;
        for hook in &self.hooks {
            let next = hook.turn_complete(ctx).await;
            if directive == TurnEndDirective::None {
                directive = next;
            }
        }
        directive
    }

    async fn provider_request(&self, draft: &mut RequestDraft<'_>) {
        for hook in &self.hooks {
            hook.provider_request(draft).await;
        }
    }

    async fn compact_before(&self, ctx: &CompactCtx) -> CompactReply {
        let mut reply = CompactReply::default();
        for hook in &self.hooks {
            reply = reply.merge(hook.compact_before(ctx).await);
        }
        reply
    }

    async fn compact_after(&self, ctx: &CompactAfterCtx) {
        for hook in &self.hooks {
            hook.compact_after(ctx).await;
        }
    }

    async fn mode_changed(&self, ctx: &ModeChangedCtx) {
        for hook in &self.hooks {
            hook.mode_changed(ctx).await;
        }
    }

    async fn model_changed(&self, ctx: &ModelChangedCtx) {
        for hook in &self.hooks {
            hook.model_changed(ctx).await;
        }
    }

    async fn roots_changed(&self, ctx: &RootsChangedCtx) {
        for hook in &self.hooks {
            hook.roots_changed(ctx).await;
        }
    }

    async fn message_added(&self, ctx: &MessageAddedCtx) {
        for hook in &self.hooks {
            hook.message_added(ctx).await;
        }
    }

    async fn usage_updated(&self, ctx: &UsageUpdatedCtx) {
        for hook in &self.hooks {
            hook.usage_updated(ctx).await;
        }
    }

    async fn turn_error(&self, ctx: &TurnErrorCtx) {
        for hook in &self.hooks {
            hook.turn_error(ctx).await;
        }
    }

    async fn inject_notes(&self, ctx: &InjectCtx) -> Vec<Note> {
        let mut notes = Vec::new();
        for hook in &self.hooks {
            if hook.wants(HookEvent::ContextInject) {
                notes.extend(hook.inject_notes(ctx).await);
            }
        }
        notes
    }

    fn wants(&self, event: HookEvent) -> bool {
        self.hooks.iter().any(|hook| hook.wants(event))
    }

    fn patched_by(&self, tool_use_id: &str, owners: &[String]) {
        let mut warned = self.warned.lock().unwrap_or_else(|e| e.into_inner());
        for (i, first) in owners.iter().enumerate() {
            for second in &owners[i + 1..] {
                if first == second {
                    continue;
                }
                let pair = if first < second {
                    (first.clone(), second.clone())
                } else {
                    (second.clone(), first.clone())
                };
                if warned.insert(pair) {
                    tracing::warn!(
                        tool_use_id,
                        first = %first,
                        second = %second,
                        "two hooks changed one tool call; one may undo the other"
                    );
                }
            }
        }
    }

    async fn settle(&self) {
        for hook in &self.hooks {
            hook.settle().await;
        }
    }
}

/// Tell the hooks that usage was reported for `session`.
pub(crate) async fn notify_usage(
    hooks: &dyn Hooks,
    session: &SessionRecord,
    turn: rb_schema::usage::Usage,
    context_window: Option<u32>,
) {
    if !hooks.wants(HookEvent::UsageUpdated) {
        return;
    }
    hooks
        .usage_updated(&UsageUpdatedCtx {
            session_id: session.id.clone(),
            turn,
            session_total: session.usage_total.clone(),
            context_tokens: session.last_context_tokens,
            context_window,
        })
        .await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::Mutex;

    /// A hook that answers each event with a fixed value and records that it
    /// ran.
    #[derive(Default)]
    struct Scripted {
        name: &'static str,
        log: Arc<Mutex<Vec<String>>>,
        check: Option<ToolCheckVerdict>,
        call: Option<ToolVerdict>,
        patch: Option<ToolResultPatch>,
        submit: Option<PromptSubmitResult>,
        end: Option<TurnEndDirective>,
        compact: Option<CompactReply>,
        spawn: Option<SpawnVerdict>,
        approval: Option<ApprovalVerdict>,
    }

    impl Scripted {
        fn note(&self, what: &str) {
            self.log
                .lock()
                .unwrap()
                .push(format!("{}:{what}", self.name));
        }
    }

    #[async_trait]
    impl Hooks for Scripted {
        async fn prompt_submit(&self, _: &PromptSubmitCtx) -> PromptSubmitResult {
            self.note("submit");
            self.submit.clone().unwrap_or_default()
        }

        async fn tool_check(&self, _: &ToolCheckCtx) -> ToolCheckVerdict {
            self.note("check");
            self.check.clone().unwrap_or_default()
        }

        async fn tool_call(&self, ctx: &ToolRunCtx) -> ToolVerdict {
            self.note(&format!("call {}", ctx.call.input));
            self.call.clone().unwrap_or_default()
        }

        async fn tool_result(&self, ctx: &ToolResultCtx) -> ToolResultPatch {
            self.note(&format!("result {} {:?}", ctx.output, ctx.modified_by));
            self.patch.clone().unwrap_or_default()
        }

        async fn agent_spawn(&self, _: &SpawnCtx) -> SpawnVerdict {
            self.note("spawn");
            self.spawn.clone().unwrap_or_default()
        }

        async fn approval_requested(&self, _: &ApprovalRequestCtx) -> ApprovalVerdict {
            self.note("approval");
            self.approval.clone().unwrap_or_default()
        }

        async fn turn_complete(&self, _: &TurnEndCtx) -> TurnEndDirective {
            self.note("end");
            self.end.clone().unwrap_or_default()
        }

        async fn compact_before(&self, _: &CompactCtx) -> CompactReply {
            self.note("compact");
            self.compact.clone().unwrap_or_default()
        }

        async fn turn_start(&self, _: &TurnStartCtx) {
            self.note("start");
        }
    }

    fn bus(hooks: Vec<Scripted>) -> (HookBus, Arc<Mutex<Vec<String>>>) {
        let log = Arc::new(Mutex::new(Vec::new()));
        let hooks = hooks
            .into_iter()
            .map(|mut hook| {
                hook.log = log.clone();
                Arc::new(hook) as Arc<dyn Hooks>
            })
            .collect();
        (HookBus::new(hooks), log)
    }

    fn named(name: &'static str) -> Scripted {
        Scripted {
            name,
            ..Scripted::default()
        }
    }

    fn call_ctx() -> ToolCallCtx {
        ToolCallCtx {
            session_id: "s".into(),
            turn_id: "t".into(),
            tool: "shell".into(),
            tool_use_id: "c1".into(),
            input: json!("v0"),
            cwd: "/".into(),
            agent: None,
            mode: "regular".into(),
            category: "execute".into(),
            resources: vec![],
            command: None,
            mcp: None,
        }
    }

    fn run_ctx() -> ToolRunCtx {
        ToolRunCtx {
            call: call_ctx(),
            approved: false,
        }
    }

    fn check_ctx() -> ToolCheckCtx {
        ToolCheckCtx {
            call: call_ctx(),
            decision: GateLabel::Allow,
            reason: None,
            rule: None,
        }
    }

    fn result_ctx() -> ToolResultCtx {
        ToolResultCtx {
            call: call_ctx(),
            output: "out".into(),
            is_error: false,
            duration_ms: 1,
            truncated: false,
            modified_by: vec![],
        }
    }

    fn lines(log: &Arc<Mutex<Vec<String>>>) -> Vec<String> {
        log.lock().unwrap().clone()
    }

    #[tokio::test]
    async fn the_most_restrictive_check_wins() {
        let (bus, _) = bus(vec![
            Scripted {
                check: Some(ToolCheckVerdict::Ask { reason: "a".into() }),
                ..named("a")
            },
            Scripted {
                check: Some(ToolCheckVerdict::Deny { reason: "d".into() }),
                ..named("b")
            },
            Scripted {
                check: Some(ToolCheckVerdict::Ask { reason: "z".into() }),
                ..named("c")
            },
        ]);
        assert_eq!(
            bus.tool_check(&check_ctx()).await,
            ToolCheckVerdict::Deny { reason: "d".into() }
        );
    }

    #[tokio::test]
    async fn deny_wins_for_tool_call_and_stops_the_rest() {
        let (bus, log) = bus(vec![
            Scripted {
                call: Some(ToolVerdict::Rewrite { input: json!("v1") }),
                ..named("a")
            },
            Scripted {
                call: Some(ToolVerdict::Deny {
                    reason: "no".into(),
                }),
                ..named("b")
            },
            named("c"),
        ]);
        assert_eq!(
            bus.tool_call(&run_ctx()).await,
            ToolVerdict::Deny {
                reason: "no".into()
            }
        );
        // The second hook saw the first one's input. The third never ran.
        assert_eq!(lines(&log), ["a:call \"v0\"", "b:call \"v1\""]);
    }

    #[tokio::test]
    async fn rewritten_inputs_chain_and_the_last_one_stands() {
        let (bus, log) = bus(vec![
            Scripted {
                call: Some(ToolVerdict::Rewrite { input: json!("v1") }),
                ..named("a")
            },
            Scripted {
                call: Some(ToolVerdict::Rewrite { input: json!("v2") }),
                ..named("b")
            },
            named("c"),
        ]);
        assert_eq!(
            bus.tool_call(&run_ctx()).await,
            ToolVerdict::Rewrite { input: json!("v2") }
        );
        assert_eq!(
            lines(&log),
            ["a:call \"v0\"", "b:call \"v1\"", "c:call \"v2\""]
        );
    }

    #[tokio::test]
    async fn the_first_synthetic_result_stops_the_run_and_later_hooks() {
        let (bus, log) = bus(vec![
            Scripted {
                call: Some(ToolVerdict::Replace {
                    output: "fake".into(),
                    is_error: false,
                }),
                ..named("a")
            },
            named("b"),
        ]);
        assert_eq!(
            bus.tool_call(&run_ctx()).await,
            ToolVerdict::Replace {
                output: "fake".into(),
                is_error: false
            }
        );
        assert_eq!(lines(&log).len(), 1);
    }

    #[tokio::test]
    async fn result_patches_chain_and_later_hooks_see_the_patched_result() {
        let (bus, log) = bus(vec![
            Scripted {
                patch: Some(ToolResultPatch {
                    append: Some("one".into()),
                    owners: vec!["a".into()],
                    ..ToolResultPatch::default()
                }),
                ..named("a")
            },
            Scripted {
                patch: Some(ToolResultPatch {
                    append: Some("two".into()),
                    owners: vec!["b".into()],
                    ..ToolResultPatch::default()
                }),
                ..named("b")
            },
            named("c"),
        ]);
        let patch = bus.tool_result(&result_ctx()).await;
        // Each hook's text says whose it is: a Rust hook is the host.
        assert_eq!(patch.append.as_deref(), Some("[host] one\n[host] two"));
        assert_eq!(patch.owners, ["a", "b"]);
        assert_eq!(
            patch.marks,
            [
                PatchMark {
                    owner: "a".into(),
                    change: PatchChange::Append
                },
                PatchMark {
                    owner: "b".into(),
                    change: PatchChange::Append
                },
            ]
        );
        assert_eq!(
            lines(&log),
            [
                "a:result out []",
                "b:result out\n[host] one [\"a\"]",
                "c:result out\n[host] one\n[host] two [\"a\", \"b\"]"
            ]
        );
    }

    #[tokio::test]
    async fn the_first_refusal_wins_for_submit_spawn_and_approval() {
        let (bus, log) = bus(vec![
            Scripted {
                submit: Some(PromptSubmitResult::Block { reason: "x".into() }),
                spawn: Some(SpawnVerdict::Deny { reason: "x".into() }),
                approval: Some(ApprovalVerdict::Deny { reason: "x".into() }),
                ..named("a")
            },
            Scripted {
                submit: Some(PromptSubmitResult::Block { reason: "y".into() }),
                ..named("b")
            },
        ]);
        let submit = PromptSubmitCtx {
            session_id: "s".into(),
            text: "t".into(),
            mentions: vec![],
            origin: TurnOrigin::Client,
        };
        assert_eq!(
            bus.prompt_submit(&submit).await,
            PromptSubmitResult::Block { reason: "x".into() }
        );
        let spawn = SpawnCtx {
            session_id: "s".into(),
            agent: "a".into(),
            task: "t".into(),
            cwd: "/".into(),
            provider: "p".into(),
            model: "m".into(),
            mode: "regular".into(),
            backend: "native".into(),
            depth: 1,
            child_session_id: "c".into(),
            context: "task".into(),
            isolation: "shared".into(),
        };
        assert_eq!(
            bus.agent_spawn(&spawn).await,
            SpawnVerdict::Deny { reason: "x".into() }
        );
        let approval = ApprovalRequestCtx {
            session_id: "s".into(),
            items: vec![],
        };
        assert_eq!(
            bus.approval_requested(&approval).await,
            ApprovalVerdict::Deny { reason: "x".into() }
        );
        assert_eq!(lines(&log), ["a:submit", "a:spawn", "a:approval"]);
    }

    #[tokio::test]
    async fn the_first_continue_wins_and_every_hook_sees_the_end() {
        let (bus, log) = bus(vec![
            named("a"),
            Scripted {
                end: Some(TurnEndDirective::Continue {
                    text: "first".into(),
                }),
                ..named("b")
            },
            Scripted {
                end: Some(TurnEndDirective::Continue {
                    text: "second".into(),
                }),
                ..named("c")
            },
        ]);
        let ctx = TurnEndCtx {
            session_id: "s".into(),
            turn_id: "t".into(),
            stop_reason: "end_turn".into(),
            origin: TurnOrigin::Client,
            continuations: 0,
            error: None,
            cwd: "/".into(),
        };
        assert_eq!(
            bus.turn_complete(&ctx).await,
            TurnEndDirective::Continue {
                text: "first".into()
            }
        );
        assert_eq!(lines(&log), ["a:end", "b:end", "c:end"]);
    }

    #[tokio::test]
    async fn compact_before_merges_skip_summary_and_instructions() {
        let ctx = CompactCtx {
            session_id: "s".into(),
            trigger: rb_schema::transcript::CompactionTrigger::Auto,
            context_tokens: 1,
            context_window: None,
            focus: None,
        };
        let (instructions, _) = bus(vec![
            Scripted {
                compact: Some(CompactReply::of(CompactDirective::Instructions("a".into()))),
                ..named("a")
            },
            Scripted {
                compact: Some(CompactReply::of(CompactDirective::Instructions("b".into()))),
                ..named("b")
            },
        ]);
        assert_eq!(
            instructions.compact_before(&ctx).await.directive,
            CompactDirective::Instructions("a\n\nb".into())
        );
        let (summary, _) = bus(vec![
            Scripted {
                compact: Some(CompactReply::of(CompactDirective::Summary("first".into()))),
                ..named("a")
            },
            Scripted {
                compact: Some(CompactReply::of(CompactDirective::Summary("second".into()))),
                ..named("b")
            },
            Scripted {
                compact: Some(CompactReply::of(CompactDirective::Instructions("i".into()))),
                ..named("c")
            },
        ]);
        assert_eq!(
            summary.compact_before(&ctx).await.directive,
            CompactDirective::Summary("first".into())
        );
        let (skip, _) = bus(vec![
            Scripted {
                compact: Some(CompactReply::of(CompactDirective::Summary("s".into()))),
                ..named("a")
            },
            Scripted {
                compact: Some(CompactReply::of(CompactDirective::Skip {
                    reason: "r".into(),
                })),
                ..named("b")
            },
        ]);
        assert_eq!(
            skip.compact_before(&ctx).await.directive,
            CompactDirective::Skip { reason: "r".into() }
        );
    }

    #[tokio::test]
    async fn compact_before_collects_preserved_keys_and_the_first_wins_a_repeat() {
        let ctx = CompactCtx {
            session_id: "s".into(),
            trigger: rb_schema::transcript::CompactionTrigger::Auto,
            context_tokens: 1,
            context_window: None,
            focus: None,
        };
        let keep = |pairs: &[(&str, i64)]| CompactReply {
            directive: CompactDirective::Default,
            preserve: pairs
                .iter()
                .map(|(key, value)| ((*key).to_string(), serde_json::json!(value)))
                .collect(),
        };
        let (bus, _) = bus(vec![
            Scripted {
                compact: Some(keep(&[("todo", 1), ("plan", 2)])),
                ..named("a")
            },
            Scripted {
                compact: Some(keep(&[("todo", 9), ("notes", 3)])),
                ..named("b")
            },
        ]);
        let reply = bus.compact_before(&ctx).await;
        assert_eq!(reply.directive, CompactDirective::Default);
        assert_eq!(
            serde_json::to_value(&reply.preserve).unwrap(),
            serde_json::json!({"notes": 3, "plan": 2, "todo": 1})
        );
    }

    #[tokio::test]
    async fn passive_events_reach_every_producer() {
        let (bus, log) = bus(vec![named("a"), named("b")]);
        bus.turn_start(&TurnStartCtx {
            session_id: "s".into(),
            turn_id: "t".into(),
            origin: TurnOrigin::Client,
        })
        .await;
        assert_eq!(lines(&log), ["a:start", "b:start"]);
    }

    #[test]
    fn a_draft_appends_and_never_reorders() {
        let mut request = ProviderRequest {
            model: "m".into(),
            system: vec![SystemBlock {
                text: "base".into(),
                cache: true,
            }],
            ..Default::default()
        };
        let mut draft = RequestDraft::new(&mut request);
        draft.append_system("late");
        draft.append_user_text("note");
        assert_eq!(request.system.len(), 2);
        assert!(request.system[0].cache);
        assert!(!request.system[1].cache);
        assert_eq!(request.messages.len(), 1);
    }
}
