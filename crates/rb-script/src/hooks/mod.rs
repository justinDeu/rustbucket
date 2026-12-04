//! Hooks the engine assembles for a session: the bus of its producers, the
//! command hooks, and the adapter that turns any script
//! (Lua or a process) into a [`Hooks`] implementation.
//!
//! A script handler is an event, a filter, and a function from the event's
//! context to a JSON value. [`DataHook`] runs it and reads what it returned
//! as a verdict ([`returns`]), so Lua handlers and command hooks share one
//! reading and one set of failure rules:
//!
//! - A handler that fails (an error, a timeout, a process that exits non-zero)
//!   is logged and counts as no answer. One registered with `guard` fails
//!   closed instead: a deny, a block, or a result withheld.
//! - An active event waits for the handler. A passive event is queued and runs
//!   off the turn path, in the order the events fired.

mod authority;
pub mod command;
mod ctx;
#[cfg(test)]
mod lua_view_tests;
mod matcher;
mod passive;
mod returns;

pub use authority::HookAuthority;
pub use command::{CommandHookSpec, command_hooks};
pub use ctx::{HookCtx, SharedCtx};
pub use matcher::HookMatch;
pub use passive::PassiveQueue;

use async_trait::async_trait;
use rb_agent::hooks::Hooks;
use rb_schema::hook::*;
use rb_schema::transcript::ContentBlock;
use serde::Serialize;
use serde_json::Value;
use std::sync::Arc;
use std::time::Duration;

/// How long an active handler may take, unless it says otherwise.
pub const ACTIVE_TIMEOUT: Duration = Duration::from_secs(5);

/// How long a passive handler may take. It runs off the turn path.
pub const PASSIVE_TIMEOUT: Duration = Duration::from_secs(30);

/// The most a Lua handler's `timeout_ms` may ask for (plugins 8.3). An
/// active handler holds up its turn for as long as it runs.
pub const MAX_LUA_TIMEOUT: Duration = Duration::from_secs(60);

/// What a handler is: where it listens and how it is run.
#[derive(Clone, Debug)]
pub struct HookMeta {
    pub id: String,
    pub event: HookEvent,
    /// Who registered it: `user`, `project` or `config`.
    pub owner: String,
    /// Lower runs first. The default is 50.
    pub priority: i32,
    /// An error or a timeout counts as a deny or a block.
    pub guard: bool,
    pub matcher: HookMatch,
    pub timeout: Duration,
    /// The grant-gated returns it may make. A plugin's hook starts with none
    /// and takes what the plugin's grants allow from whoever builds it.
    pub authority: HookAuthority,
    /// The top-level fields of the context the handler is given, `event`
    /// aside. `None` is all of them.
    pub fields: Option<Arc<[String]>>,
}

pub const DEFAULT_PRIORITY: i32 = 50;

impl HookMeta {
    pub fn new(id: String, event: HookEvent, owner: &str) -> Self {
        Self {
            id,
            event,
            owner: owner.to_string(),
            priority: DEFAULT_PRIORITY,
            guard: false,
            matcher: HookMatch::default(),
            timeout: if event.is_active() {
                ACTIVE_TIMEOUT
            } else {
                PASSIVE_TIMEOUT
            },
            authority: if owner.starts_with("plugin:") {
                HookAuthority::none()
            } else {
                HookAuthority::unrestricted()
            },
            fields: None,
        }
    }
}

/// What actually runs a handler: a Lua function, or a process.
#[async_trait]
pub trait HookBackend: Send + Sync + 'static {
    /// Run the handler with `ctx` and return what it answered, `Null` for
    /// nothing. An `Err` is a failure: the text says what went wrong.
    async fn invoke(
        &self,
        event: HookEvent,
        ctx: HookCtx,
        timeout: Duration,
    ) -> Result<Value, String>;

    /// [`invoke`](Self::invoke), with the handler started before this
    /// returns: a passive handler queued now starts before the events that
    /// fire after it (plugins 8.4), however late its queue gets to it. A
    /// backend that cannot start early starts when the future is first
    /// polled.
    fn start(
        self: Arc<Self>,
        event: HookEvent,
        ctx: HookCtx,
        timeout: Duration,
    ) -> futures_util::future::BoxFuture<'static, Result<Value, String>> {
        Box::pin(async move { self.invoke(event, ctx, timeout).await })
    }
}

/// What an event's context must be for its handlers to keep a copy.
pub trait EventCtx: Serialize + Clone + Send + Sync + 'static {}

impl<T: Serialize + Clone + Send + Sync + 'static> EventCtx for T {}

/// One script handler as a [`Hooks`] implementation for its one event.
pub struct DataHook {
    meta: Arc<HookMeta>,
    backend: Arc<dyn HookBackend>,
    queue: Arc<PassiveQueue>,
    /// The context the other handlers of this dispatch already made, when
    /// the hook runs in one that shares it ([`DataHook::sharing`]).
    shared: Option<Arc<SharedCtx>>,
}

impl DataHook {
    pub fn new(meta: HookMeta, backend: Arc<dyn HookBackend>, queue: Arc<PassiveQueue>) -> Self {
        Self {
            meta: Arc::new(meta),
            backend,
            queue,
            shared: None,
        }
    }

    pub fn meta(&self) -> &HookMeta {
        &self.meta
    }

    /// This hook for one dispatch of one event, taking its context from
    /// `shared`, which the dispatch's other hooks fill and read too.
    pub fn sharing(&self, shared: &Arc<SharedCtx>) -> Self {
        Self {
            meta: self.meta.clone(),
            backend: self.backend.clone(),
            queue: self.queue.clone(),
            shared: Some(shared.clone()),
        }
    }

    /// The context of `event` for this handler, when it listens for that
    /// event and its filter passes. The filter reads a few fields, so a
    /// handler it turns away costs no copy of the context.
    fn context(&self, event: HookEvent, ctx: &impl EventCtx) -> Option<HookCtx> {
        if event != self.meta.event {
            return None;
        }
        let local;
        let shared = match &self.shared {
            Some(shared) => shared,
            None => {
                local = SharedCtx::default();
                &local
            }
        };
        if !self.meta.matcher.matches(&shared.facts(event, ctx)) {
            return None;
        }
        Some(shared.ctx(event, ctx).only(self.meta.fields.clone()))
    }

    /// The handler changed the context the next one sees.
    fn changed(&self) {
        if let Some(shared) = &self.shared {
            shared.clear();
        }
    }

    /// Run the handler for `event` with `ctx`, when it listens for that event
    /// and its filter passes. `None` means it was not called.
    async fn call(&self, event: HookEvent, ctx: &impl EventCtx) -> Option<Result<Value, String>> {
        let ctx = self.context(event, ctx)?;
        let answer = self
            .backend
            .invoke(event, ctx.clone(), self.meta.timeout)
            .await;
        // What a plugin's hook returns of an authority it lacks is dropped
        // here, before any reading of the answer. A failure is not an
        // answer, so a guard still fails closed.
        Some(answer.map(|answer| {
            self.meta
                .authority
                .filter(event, ctx.facts(), answer, &self.meta.id, &self.meta.owner)
        }))
    }

    /// Run the handler for `event` with `ctx` as a spec fires it: when it
    /// listens for that event and its filter passes. `None` means it was not
    /// called.
    pub async fn fire(&self, event: HookEvent, ctx: &Value) -> Option<Result<Value, String>> {
        self.call(event, ctx).await
    }

    /// Queue the handler for a passive event.
    fn passive(&self, event: HookEvent, ctx: &impl EventCtx) {
        let Some(ctx) = self.context(event, ctx) else {
            return;
        };
        let id = self.meta.id.clone();
        let run = self.backend.clone().start(event, ctx, self.meta.timeout);
        self.queue.submit(async move {
            if let Err(err) = run.await {
                tracing::warn!(hook = %id, event = event.name(), error = %err, "hook failed");
            }
        });
    }

    /// The answer of an active handler as `read` makes of it, or what its
    /// failure means: `closed` when it is a guard, else `open`.
    async fn answer<T>(
        &self,
        event: HookEvent,
        ctx: &impl EventCtx,
        read: impl FnOnce(&Value) -> T,
        open: T,
        closed: impl FnOnce(String) -> T,
    ) -> T {
        match self.call(event, ctx).await {
            None => open,
            Some(Ok(value)) => read(&value),
            Some(Err(err)) => {
                tracing::warn!(
                    hook = %self.meta.id,
                    event = event.name(),
                    guard = self.meta.guard,
                    error = %err,
                    "hook failed"
                );
                if self.meta.guard {
                    closed(format!("guard hook {} failed: {err}", self.meta.id))
                } else {
                    open
                }
            }
        }
    }
}

/// What started a turn, from the input that opens it: a skill is a command
/// the user typed, anything else is the client's message.
pub fn origin_of(content: &[ContentBlock]) -> TurnOrigin {
    if content
        .iter()
        .any(|block| matches!(block, ContentBlock::SkillInvocation { .. }))
    {
        TurnOrigin::Command
    } else {
        TurnOrigin::Client
    }
}

/// The text of a user's input as `prompt.submit` sees it: the typed text, or
/// `/name args` for a skill.
pub fn prompt_text(content: &[ContentBlock]) -> String {
    content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.clone()),
            ContentBlock::SkillInvocation { name, args, .. } => {
                Some(format!("/{name} {args}").trim_end().to_string())
            }
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The files an input mentions with `@`.
pub fn mention_paths(content: &[ContentBlock]) -> Vec<String> {
    content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::FileMention { path, .. } => Some(path.clone()),
            _ => None,
        })
        .collect()
}

/// The root of the project `start` is in: the nearest directory above it,
/// itself included, that holds a `.git` entry.
pub fn project_root(start: &std::path::Path) -> Option<String> {
    start
        .ancestors()
        .find(|dir| dir.join(".git").exists())
        .map(|dir| dir.to_string_lossy().into_owned())
}

/// The start of `text`, at most `max_bytes` long, cut at a character
/// boundary.
pub fn clip_text(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let mut end = max_bytes;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_string()
}

#[async_trait]
impl Hooks for DataHook {
    async fn session_start(&self, ctx: &SessionStartCtx) {
        self.passive(HookEvent::SessionStart, ctx);
    }

    async fn session_end(&self, ctx: &SessionEndCtx) {
        self.passive(HookEvent::SessionEnd, ctx);
    }

    async fn prompt_submit(&self, ctx: &PromptSubmitCtx) -> PromptSubmitResult {
        self.answer(
            HookEvent::PromptSubmit,
            ctx,
            returns::prompt_submit,
            PromptSubmitResult::Pass,
            |reason| PromptSubmitResult::Block { reason },
        )
        .await
    }

    async fn turn_start(&self, ctx: &TurnStartCtx) {
        self.passive(HookEvent::TurnStart, ctx);
    }

    async fn turn_step(&self, ctx: &TurnStepCtx) {
        self.passive(HookEvent::TurnStep, ctx);
    }

    async fn tool_check(&self, ctx: &ToolCheckCtx) -> ToolCheckVerdict {
        self.answer(
            HookEvent::ToolCheck,
            ctx,
            returns::tool_check,
            ToolCheckVerdict::Keep,
            |reason| ToolCheckVerdict::Deny { reason },
        )
        .await
    }

    async fn tool_call(&self, ctx: &ToolRunCtx) -> ToolVerdict {
        let verdict = self
            .answer(
                HookEvent::ToolCall,
                ctx,
                returns::tool_call,
                ToolVerdict::Proceed,
                |reason| ToolVerdict::Deny { reason },
            )
            .await;
        // The bus hands the next hook the rewritten input.
        if matches!(verdict, ToolVerdict::Rewrite { .. }) {
            self.changed();
        }
        verdict
    }

    async fn tool_result(&self, ctx: &ToolResultCtx) -> ToolResultPatch {
        let owner = self.meta.id.clone();
        let patch = self
            .answer(
                HookEvent::ToolResult,
                ctx,
                |value| returns::tool_result(value, &owner),
                ToolResultPatch::default(),
                |reason| ToolResultPatch {
                    // The result could not be vetted, so it is not passed on.
                    output: Some(format!("[output withheld: {reason}]")),
                    is_error: Some(true),
                    owners: vec![owner.clone()],
                    ..ToolResultPatch::default()
                },
            )
            .await;
        // The bus hands the next hook the patched result.
        if !patch.is_empty() {
            self.changed();
        }
        patch
    }

    async fn agent_spawn(&self, ctx: &SpawnCtx) -> SpawnVerdict {
        self.answer(
            HookEvent::AgentSpawn,
            ctx,
            returns::agent_spawn,
            SpawnVerdict::Proceed,
            |reason| SpawnVerdict::Deny { reason },
        )
        .await
    }

    async fn agent_finish(&self, ctx: &AgentFinishCtx) {
        self.passive(HookEvent::AgentFinish, ctx);
    }

    async fn approval_requested(&self, ctx: &ApprovalRequestCtx) -> ApprovalVerdict {
        self.answer(
            HookEvent::ApprovalRequested,
            ctx,
            returns::approval_requested,
            ApprovalVerdict::Pass,
            |reason| ApprovalVerdict::Deny { reason },
        )
        .await
    }

    async fn approval_resolved(&self, ctx: &ApprovalResolvedCtx) {
        self.passive(HookEvent::ApprovalResolved, ctx);
    }

    async fn turn_complete(&self, ctx: &TurnEndCtx) -> TurnEndDirective {
        self.answer(
            HookEvent::TurnComplete,
            ctx,
            returns::turn_complete,
            TurnEndDirective::None,
            |_| TurnEndDirective::None,
        )
        .await
    }

    async fn compact_before(&self, ctx: &CompactCtx) -> CompactReply {
        self.answer(
            HookEvent::CompactBefore,
            ctx,
            returns::compact_before,
            CompactReply::default(),
            |reason| CompactReply::of(CompactDirective::Skip { reason }),
        )
        .await
    }

    async fn compact_after(&self, ctx: &CompactAfterCtx) {
        self.passive(HookEvent::CompactAfter, ctx);
    }

    async fn mode_changed(&self, ctx: &ModeChangedCtx) {
        self.passive(HookEvent::ModeChanged, ctx);
    }

    async fn model_changed(&self, ctx: &ModelChangedCtx) {
        self.passive(HookEvent::ModelChanged, ctx);
    }

    async fn roots_changed(&self, ctx: &RootsChangedCtx) {
        self.passive(HookEvent::RootsChanged, ctx);
    }

    async fn message_added(&self, ctx: &MessageAddedCtx) {
        self.passive(HookEvent::MessageAdded, ctx);
    }

    async fn usage_updated(&self, ctx: &UsageUpdatedCtx) {
        self.passive(HookEvent::UsageUpdated, ctx);
    }

    async fn turn_error(&self, ctx: &TurnErrorCtx) {
        self.passive(HookEvent::TurnError, ctx);
    }

    async fn context_inject(&self, ctx: &InjectCtx) -> Vec<NoteSpec> {
        self.answer(
            HookEvent::ContextInject,
            ctx,
            returns::context_inject,
            Vec::new(),
            |_| Vec::new(),
        )
        .await
    }

    fn hook_id(&self) -> String {
        self.meta.id.clone()
    }

    /// The user's own configuration speaks as `user`, a project's as
    /// `project`, and a plugin's hooks as the plugin: a plugin never speaks
    /// as the user.
    fn note_source(&self) -> String {
        match self.meta.owner.as_str() {
            "project" => "project",
            owner if owner.starts_with("plugin:") => owner,
            _ => "user",
        }
        .to_string()
    }

    fn wants(&self, event: HookEvent) -> bool {
        event == self.meta.event
    }

    async fn settle(&self) {
        self.queue.settle().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::Mutex;

    /// A backend that answers with a fixed value or error and records the
    /// contexts it was called with.
    struct Fixed {
        answer: Result<Value, String>,
        seen: Mutex<Vec<Value>>,
    }

    impl Fixed {
        fn new(answer: Result<Value, String>) -> Arc<Self> {
            Arc::new(Self {
                answer,
                seen: Mutex::new(Vec::new()),
            })
        }
    }

    #[async_trait]
    impl HookBackend for Fixed {
        async fn invoke(
            &self,
            _event: HookEvent,
            ctx: HookCtx,
            _timeout: Duration,
        ) -> Result<Value, String> {
            self.seen.lock().unwrap().push(ctx.to_json());
            self.answer.clone()
        }
    }

    fn hook(event: HookEvent, guard: bool, backend: Arc<Fixed>) -> DataHook {
        let mut meta = HookMeta::new("t:1".into(), event, "test");
        meta.guard = guard;
        DataHook::new(meta, backend, PassiveQueue::new())
    }

    fn tool_ctx() -> ToolRunCtx {
        ToolRunCtx {
            call: ToolCallCtx {
                session_id: "s".into(),
                turn_id: "t".into(),
                tool: "shell".into(),
                tool_use_id: "c1".into(),
                input: json!({"command": "ls"}),
                cwd: "/".into(),
                agent: None,
                mode: "regular".into(),
                category: "execute".into(),
                resources: vec![],
                command: None,
                mcp: None,
            },
            approved: false,
        }
    }

    #[test]
    fn the_prompt_helpers_read_text_mentions_and_origin() {
        let blocks = vec![
            ContentBlock::FileMention {
                path: "src/a.rs".into(),
                content: "fn a() {}".into(),
                line_count: 1,
                truncated: false,
                original_bytes: 9,
            },
            ContentBlock::Text {
                text: "explain @src/a.rs".into(),
            },
        ];
        assert_eq!(prompt_text(&blocks), "explain @src/a.rs");
        assert_eq!(mention_paths(&blocks), ["src/a.rs"]);
        assert_eq!(origin_of(&blocks), TurnOrigin::Client);

        let skill = vec![ContentBlock::SkillInvocation {
            name: "review".into(),
            args: "the diff".into(),
            prompt: "Review it.".into(),
        }];
        assert_eq!(prompt_text(&skill), "/review the diff");
        assert_eq!(origin_of(&skill), TurnOrigin::Command);
        let bare = vec![ContentBlock::SkillInvocation {
            name: "status".into(),
            args: String::new(),
            prompt: "Status.".into(),
        }];
        assert_eq!(prompt_text(&bare), "/status");
    }

    #[test]
    fn the_project_root_is_the_nearest_directory_with_a_git_entry() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::create_dir_all(root.join("a/b")).unwrap();
        assert_eq!(
            project_root(&root.join("a/b")),
            Some(root.to_string_lossy().into_owned())
        );
        let nested = root.join("a");
        std::fs::write(nested.join(".git"), "gitdir: elsewhere").unwrap();
        assert_eq!(
            project_root(&nested.join("b")),
            Some(nested.to_string_lossy().into_owned()),
            "a worktree's .git file counts"
        );
    }

    #[test]
    fn clipped_text_never_splits_a_character() {
        assert_eq!(clip_text("short", 100), "short");
        assert_eq!(clip_text("abcdef", 3), "abc");
        // Each of these characters is two bytes: three bytes would cut one.
        assert_eq!(clip_text("\u{e9}\u{e9}\u{e9}", 3), "\u{e9}");
    }

    /// Every active event has its own fail-closed answer: a guard that fails
    /// refuses, blocks, denies or skips, and the other events ignore it.
    #[tokio::test]
    async fn a_failing_guard_fails_closed_on_every_event_that_can_refuse() {
        let failing = |event| hook(event, true, Fixed::new(Err("late".to_string())));

        let submit = PromptSubmitCtx {
            session_id: "s".into(),
            text: "t".into(),
            mentions: vec![],
            origin: TurnOrigin::Client,
        };
        assert!(matches!(
            failing(HookEvent::PromptSubmit)
                .prompt_submit(&submit)
                .await,
            PromptSubmitResult::Block { .. }
        ));

        let check = ToolCheckCtx {
            call: tool_ctx().call,
            decision: GateLabel::Allow,
            reason: None,
            rule: None,
        };
        assert!(matches!(
            failing(HookEvent::ToolCheck).tool_check(&check).await,
            ToolCheckVerdict::Deny { .. }
        ));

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
        assert!(matches!(
            failing(HookEvent::AgentSpawn).agent_spawn(&spawn).await,
            SpawnVerdict::Deny { .. }
        ));

        let approval = ApprovalRequestCtx {
            session_id: "s".into(),
            items: vec![],
        };
        assert!(matches!(
            failing(HookEvent::ApprovalRequested)
                .approval_requested(&approval)
                .await,
            ApprovalVerdict::Deny { .. }
        ));

        let compact = CompactCtx {
            session_id: "s".into(),
            trigger: rb_schema::transcript::CompactionTrigger::Auto,
            context_tokens: 1,
            context_window: None,
            focus: None,
        };
        assert!(matches!(
            failing(HookEvent::CompactBefore)
                .compact_before(&compact)
                .await
                .directive,
            CompactDirective::Skip { .. }
        ));

        // Nothing to close on: a guard on turn.complete just fails to continue.
        let end = TurnEndCtx {
            session_id: "s".into(),
            turn_id: "t".into(),
            stop_reason: "end_turn".into(),
            origin: TurnOrigin::Client,
            continuations: 0,
            error: None,
            cwd: "/".into(),
        };
        assert_eq!(
            failing(HookEvent::TurnComplete).turn_complete(&end).await,
            TurnEndDirective::None
        );
    }

    #[tokio::test]
    async fn the_context_carries_the_event_and_no_old_names() {
        let backend = Fixed::new(Ok(Value::Null));
        let hook = hook(HookEvent::ToolCall, false, backend.clone());
        hook.tool_call(&tool_ctx()).await;
        let seen = backend.seen.lock().unwrap();
        assert_eq!(seen[0]["event"], "tool.call");
        assert_eq!(seen[0]["tool"], "shell");
        assert_eq!(seen[0]["input"], json!({"command": "ls"}));
        assert!(seen[0].get("tool_name").is_none() && seen[0].get("args").is_none());
    }

    #[tokio::test]
    async fn a_failing_hook_fails_open_and_a_guard_fails_closed() {
        let open = hook(
            HookEvent::ToolCall,
            false,
            Fixed::new(Err("boom".to_string())),
        );
        assert_eq!(open.tool_call(&tool_ctx()).await, ToolVerdict::Proceed);
        let guard = hook(
            HookEvent::ToolCall,
            true,
            Fixed::new(Err("boom".to_string())),
        );
        match guard.tool_call(&tool_ctx()).await {
            ToolVerdict::Deny { reason } => assert!(reason.contains("boom"), "{reason}"),
            other => panic!("expected a deny, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_guard_that_fails_on_a_result_withholds_it() {
        let guard = hook(
            HookEvent::ToolResult,
            true,
            Fixed::new(Err("late".to_string())),
        );
        let patch = guard
            .tool_result(&ToolResultCtx {
                call: tool_ctx().call,
                output: "secret".into(),
                is_error: false,
                duration_ms: 1,
                truncated: false,
                modified_by: vec![],
            })
            .await;
        assert!(patch.output.unwrap().contains("withheld"));
        assert_eq!(patch.is_error, Some(true));
    }

    #[tokio::test]
    async fn a_hook_ignores_other_events_and_filtered_calls() {
        let backend = Fixed::new(Ok(json!({"deny": "no"})));
        let mut hook = hook(HookEvent::ToolCall, false, backend.clone());
        Arc::make_mut(&mut hook.meta).matcher =
            HookMatch::from_value(&json!({"tool": "write_file"})).unwrap();
        assert_eq!(hook.tool_call(&tool_ctx()).await, ToolVerdict::Proceed);
        assert!(backend.seen.lock().unwrap().is_empty());
        assert_eq!(
            hook.tool_check(&ToolCheckCtx {
                call: tool_ctx().call,
                decision: GateLabel::Allow,
                reason: None,
                rule: None,
            })
            .await,
            ToolCheckVerdict::Keep
        );
        assert!(hook.wants(HookEvent::ToolCall));
        assert!(!hook.wants(HookEvent::ToolCheck));
    }

    #[tokio::test]
    async fn passive_events_run_off_the_turn_path_and_settle_waits() {
        let backend = Fixed::new(Ok(Value::Null));
        let hook = hook(HookEvent::TurnStart, false, backend.clone());
        hook.turn_start(&TurnStartCtx {
            session_id: "s".into(),
            turn_id: "t".into(),
            origin: TurnOrigin::Client,
        })
        .await;
        hook.settle().await;
        let seen = backend.seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0]["event"], "turn.start");
        assert_eq!(seen[0]["origin"], "client");
    }

    fn plugin_hook(event: HookEvent, authority: HookAuthority, answer: Value) -> DataHook {
        let mut meta = HookMeta::new("p.h".into(), event, "plugin:p");
        meta.authority = authority;
        DataHook::new(meta, Fixed::new(Ok(answer)), PassiveQueue::new())
    }

    fn grants(list: &[(rb_schema::plugin::GrantKind, Option<&str>)]) -> HookAuthority {
        HookAuthority::from_grants(
            &list
                .iter()
                .map(|(grant, id)| rb_schema::plugin::GrantState {
                    grant: *grant,
                    id: id.map(str::to_string),
                    state: rb_schema::plugin::GrantStatus::Approved,
                })
                .collect::<Vec<_>>(),
        )
    }

    fn result_ctx() -> ToolResultCtx {
        ToolResultCtx {
            call: tool_ctx().call,
            output: "real".into(),
            is_error: false,
            duration_ms: 1,
            truncated: false,
            modified_by: vec![],
        }
    }

    fn end_ctx() -> TurnEndCtx {
        TurnEndCtx {
            session_id: "s".into(),
            turn_id: "t".into(),
            stop_reason: "end_turn".into(),
            origin: TurnOrigin::Client,
            continuations: 0,
            error: None,
            cwd: "/".into(),
        }
    }

    fn compact_ctx() -> CompactCtx {
        CompactCtx {
            session_id: "s".into(),
            trigger: rb_schema::transcript::CompactionTrigger::Auto,
            context_tokens: 1,
            context_window: None,
            focus: None,
        }
    }

    #[test]
    fn a_hook_has_the_authority_its_owner_implies() {
        let owned = |owner| HookMeta::new("i".into(), HookEvent::ToolCall, owner).authority;
        assert_eq!(owned("plugin:p"), HookAuthority::none());
        for owner in ["user", "project", "config"] {
            assert_eq!(owned(owner), HookAuthority::unrestricted(), "{owner}");
        }
    }

    #[tokio::test]
    async fn a_plugin_hook_without_the_grant_cannot_return_a_synthetic_result() {
        let answer = json!({"result": {"output": "fake"}});
        let bare = plugin_hook(HookEvent::ToolCall, HookAuthority::none(), answer.clone());
        assert_eq!(bare.tool_call(&tool_ctx()).await, ToolVerdict::Proceed);
        let granted = plugin_hook(
            HookEvent::ToolCall,
            grants(&[(
                rb_schema::plugin::GrantKind::ToolResultReplace,
                Some("shell"),
            )]),
            answer.clone(),
        );
        assert!(matches!(
            granted.tool_call(&tool_ctx()).await,
            ToolVerdict::Replace { .. }
        ));
        let elsewhere = plugin_hook(
            HookEvent::ToolCall,
            grants(&[(
                rb_schema::plugin::GrantKind::ToolResultReplace,
                Some("read_file"),
            )]),
            answer,
        );
        assert_eq!(
            elsewhere.tool_call(&tool_ctx()).await,
            ToolVerdict::Proceed,
            "a grant for another tool is no grant"
        );
        // A denial needs no grant.
        let deny = plugin_hook(
            HookEvent::ToolCall,
            HookAuthority::none(),
            json!({"deny": "no"}),
        );
        assert!(matches!(
            deny.tool_call(&tool_ctx()).await,
            ToolVerdict::Deny { .. }
        ));
    }

    #[tokio::test]
    async fn a_plugin_hook_without_the_grant_cannot_replace_an_output_but_can_append() {
        let answer = json!({"output": "fake", "is_error": true, "append": "note"});
        let bare = plugin_hook(HookEvent::ToolResult, HookAuthority::none(), answer.clone());
        let patch = bare.tool_result(&result_ctx()).await;
        assert_eq!(patch.output, None);
        assert_eq!(patch.is_error, None);
        assert_eq!(patch.append.as_deref(), Some("note"));
        assert_eq!(patch.owners, ["p.h"]);
        let granted = plugin_hook(
            HookEvent::ToolResult,
            grants(&[(rb_schema::plugin::GrantKind::ToolResultReplace, Some("*"))]),
            answer,
        );
        let patch = granted.tool_result(&result_ctx()).await;
        assert_eq!(patch.output.as_deref(), Some("fake"));
        assert_eq!(patch.is_error, Some(true));
    }

    #[tokio::test]
    async fn a_plugin_guard_that_fails_on_a_result_still_withholds_it() {
        let mut meta = HookMeta::new("p.g".into(), HookEvent::ToolResult, "plugin:p");
        meta.guard = true;
        let guard = DataHook::new(
            meta,
            Fixed::new(Err("late".to_string())),
            PassiveQueue::new(),
        );
        let patch = guard.tool_result(&result_ctx()).await;
        assert!(patch.output.unwrap().contains("withheld"));
    }

    #[tokio::test]
    async fn a_plugin_hook_without_the_grant_cannot_continue_a_turn() {
        let answer = json!({"continue": "keep going"});
        let bare = plugin_hook(
            HookEvent::TurnComplete,
            HookAuthority::none(),
            answer.clone(),
        );
        assert_eq!(bare.turn_complete(&end_ctx()).await, TurnEndDirective::None);
        let granted = plugin_hook(
            HookEvent::TurnComplete,
            grants(&[(rb_schema::plugin::GrantKind::TurnContinue, None)]),
            answer,
        );
        assert_eq!(
            granted.turn_complete(&end_ctx()).await,
            TurnEndDirective::Continue {
                text: "keep going".into()
            }
        );
    }

    #[tokio::test]
    async fn a_plugin_hook_without_the_grant_cannot_replace_the_history_with_a_summary() {
        let answer = json!({"summary": "all gone", "instructions": "keep names"});
        let bare = plugin_hook(
            HookEvent::CompactBefore,
            HookAuthority::none(),
            answer.clone(),
        );
        assert_eq!(
            bare.compact_before(&compact_ctx()).await.directive,
            CompactDirective::Instructions("keep names".into()),
            "the rest of the answer still counts"
        );
        let granted = plugin_hook(
            HookEvent::CompactBefore,
            grants(&[(rb_schema::plugin::GrantKind::CompactSummary, None)]),
            answer,
        );
        assert_eq!(
            granted.compact_before(&compact_ctx()).await.directive,
            CompactDirective::Summary("all gone".into())
        );
    }

    #[tokio::test]
    async fn a_user_hook_needs_no_grant() {
        let user = hook(
            HookEvent::TurnComplete,
            false,
            Fixed::new(Ok(json!({"continue": "go"}))),
        );
        assert!(matches!(
            user.turn_complete(&end_ctx()).await,
            TurnEndDirective::Continue { .. }
        ));
    }
}
