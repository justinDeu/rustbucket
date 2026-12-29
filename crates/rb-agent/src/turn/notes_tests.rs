//! The delivery point in a running turn: where notes land, why they are
//! collected, how a wake and a refusal of system messages go.

use super::{InjectOptions, RunTurnOptions, TurnInput, TurnOutcome, TurnSetup};
use crate::hooks::Hooks;
use crate::inject::InjectQueue;
use crate::session::SessionRecord;
use crate::session::store::SessionStore;
use crate::test_support::{regular_engine, turn_setup};
use rb_providers::testing::{Script, ScriptedProvider, stop, text, tool_call};
use rb_providers::{
    ModelCaps, NoteRender, Provider, ProviderError, ProviderErrorKind, RetryPolicy,
    RetryingProvider,
};
use rb_schema::event::TurnEvent;
use rb_schema::hook::{HookEvent, InjectCtx, InjectReason, Note, NoteSpec};
use rb_schema::transcript::{ContentBlock, Role, TranscriptMessage};
use rb_tools::read_file::ReadFileTool;
use rb_tools::{AllowAll, Tool, ToolSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

type Produce = dyn Fn(&InjectCtx) -> Vec<NoteSpec> + Send + Sync;

#[tokio::test]
async fn failed_delegation_save_is_not_acknowledged_on_a_subsequent_turn() {
    struct FailingLog;
    #[async_trait::async_trait]
    impl crate::session::SessionLog for FailingLog {
        async fn save(&self, _: &SessionRecord) -> anyhow::Result<()> {
            anyhow::bail!("storage unavailable")
        }
        async fn save_rewind(&self, _: &SessionRecord) -> anyhow::Result<()> {
            anyhow::bail!("storage unavailable")
        }
    }
    let mut rig = Rig::new();
    let provider = ScriptedProvider::streams(vec![vec![text("ok"), stop(None)]]);
    let setup = rig.setup(provider, Arc::new(crate::hooks::NoHooks));
    let queue = InjectQueue::new();
    let acknowledged = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = acknowledged.clone();
    queue.push_message(
        Note::from_source(
            "agent:child",
            NoteSpec::new("delegation", "inspect only")
                .kind("agent_message")
                .untrusted(),
        ),
        false,
        false,
        Arc::new(move || {
            flag.store(true, std::sync::atomic::Ordering::SeqCst);
            true
        }),
    );
    let options = || RunTurnOptions {
        inject: InjectOptions {
            queue: Some(queue.clone()),
            ..InjectOptions::default()
        },
        tool_output_dir: rig.work.join("spill"),
        ..RunTurnOptions::default()
    };
    let opts = options();
    let (tx, _) = tokio::sync::mpsc::unbounded_channel::<TurnEvent>();
    let point = super::notes::DeliveryPoint {
        setup: &setup,
        options: &opts,
        store: &FailingLog,
        sink: &tx.into(),
        spill_dir: &rig.work,
        date: "2026-10-13",
    };
    assert!(
        point
            .deliver(&mut rig.session, InjectReason::TurnStart, Vec::new(), None)
            .await
            .is_err()
    );
    assert!(!acknowledged.load(std::sync::atomic::Ordering::SeqCst));
    assert!(rig.session.messages.is_empty());
    let (tx, _) = tokio::sync::mpsc::unbounded_channel::<TurnEvent>();
    assert!(
        super::run_turn_with_options(
            &setup,
            &mut rig.session,
            &FailingLog,
            tx.into(),
            TurnInput::Continue,
            opts.clone()
        )
        .await
        .is_err()
    );
    assert!(!acknowledged.load(std::sync::atomic::Ordering::SeqCst));
    rig.run(&setup, TurnInput::Continue, opts.inject).await;
    assert!(acknowledged.load(std::sync::atomic::Ordering::SeqCst));
    assert!(rig.session.owner_inputs.is_empty());
}

/// A `context.inject` producer that records each context it is given.
struct NoteHook {
    produce: Box<Produce>,
    seen: Mutex<Vec<InjectCtx>>,
}

impl NoteHook {
    fn new(produce: impl Fn(&InjectCtx) -> Vec<NoteSpec> + Send + Sync + 'static) -> Arc<Self> {
        Arc::new(Self {
            produce: Box::new(produce),
            seen: Mutex::new(Vec::new()),
        })
    }

    fn reasons(&self) -> Vec<InjectReason> {
        self.seen.lock().unwrap().iter().map(|c| c.reason).collect()
    }
}

#[async_trait::async_trait]
impl Hooks for NoteHook {
    fn wants(&self, event: HookEvent) -> bool {
        event == HookEvent::ContextInject
    }

    fn note_source(&self) -> String {
        "plugin:probe".to_string()
    }

    async fn context_inject(&self, ctx: &InjectCtx) -> Vec<NoteSpec> {
        self.seen.lock().unwrap().push(ctx.clone());
        (self.produce)(ctx)
    }
}

struct Rig {
    _dir: tempfile::TempDir,
    work: PathBuf,
    store: SessionStore,
    session: SessionRecord,
    events: Vec<TurnEvent>,
}

impl Rig {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let work = std::fs::canonicalize(dir.path()).unwrap().join("work");
        std::fs::create_dir_all(work.join(".git")).unwrap();
        std::fs::write(work.join("a.txt"), "alpha").unwrap();
        Self {
            store: SessionStore::new(dir.path().join("sessions")),
            session: SessionRecord::new("scripted", "claude-opus-5-5", &work.to_string_lossy()),
            work,
            events: Vec::new(),
            _dir: dir,
        }
    }

    fn setup(&self, provider: Arc<dyn Provider>, hooks: Arc<dyn Hooks>) -> TurnSetup {
        let mut setup = turn_setup(
            provider,
            Arc::new(regular_engine()),
            self.work.clone(),
            &self.session.model_name,
        );
        setup.gate = Arc::new(AllowAll);
        setup.session_id = self.session.id.clone();
        setup.hooks = hooks;
        setup.tools = [Arc::new(ReadFileTool::new()) as Arc<dyn Tool>]
            .into_iter()
            .collect::<ToolSet>();
        setup
    }

    async fn run(
        &mut self,
        setup: &TurnSetup,
        input: TurnInput,
        inject: InjectOptions,
    ) -> TurnOutcome {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<TurnEvent>();
        let outcome = super::run_turn_with_options(
            setup,
            &mut self.session,
            &self.store,
            tx.into(),
            input,
            RunTurnOptions {
                inject,
                tool_output_dir: self.work.join("spill"),
                ..RunTurnOptions::default()
            },
        )
        .await
        .expect("turn");
        while let Ok(event) = rx.try_recv() {
            self.events.push(event);
        }
        outcome
    }

    async fn user_turn(&mut self, setup: &TurnSetup, text: &str, inject: InjectOptions) {
        self.session
            .messages
            .push(TranscriptMessage::user_text(text));
        self.run(setup, TurnInput::Continue, inject).await;
    }
}

fn caps(system: bool) -> Option<ModelCaps> {
    Some(ModelCaps {
        system_messages: system,
        system_clear_at: system,
    })
}

fn reminders(message: &rb_providers::ProviderMessage) -> Vec<(String, String)> {
    message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Reminder { key, text, .. } => Some((key.clone(), text.clone())),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn a_hook_note_follows_the_users_message_and_is_announced() {
    let mut rig = Rig::new();
    let hook = NoteHook::new(|_| vec![NoteSpec::new("branch", "On branch main.")]);
    let provider = ScriptedProvider::streams(vec![vec![text("ok"), stop(None)]]);
    let setup = rig.setup(provider.clone(), hook.clone());

    rig.user_turn(
        &setup,
        "hi",
        InjectOptions {
            caps: caps(true),
            ..Default::default()
        },
    )
    .await;

    let request = &provider.requests()[0];
    let roles: Vec<Role> = request.messages.iter().map(|m| m.role).collect();
    assert_eq!(roles, [Role::User, Role::Note]);
    assert_eq!(
        reminders(&request.messages[1]),
        [("probe.branch".to_string(), "On branch main.".to_string())]
    );
    assert_eq!(request.note_render, NoteRender::System);
    assert!(request.note_clear_at);
    // The first note for the model settled how its notes render.
    assert_eq!(
        rig.session.note_render.get("claude-opus-5-5"),
        Some(&NoteRender::System)
    );
    assert!(rig.events.iter().any(|event| matches!(
        event,
        TurnEvent::MessageInjected { message_index: 1, key, source, note_kind, .. }
            if key == "probe.branch" && source == "plugin:probe" && note_kind == "branch"
    )));
    assert_eq!(hook.reasons(), [InjectReason::TurnStart]);
}

#[tokio::test]
async fn a_note_said_on_every_request_reaches_the_model_once() {
    let mut rig = Rig::new();
    let hook = NoteHook::new(|_| vec![NoteSpec::new("branch", "On branch main.")]);
    let provider = ScriptedProvider::streams(vec![
        [
            tool_call("c1", "read_file", r#"{"path":"a.txt"}"#),
            vec![stop(None)],
        ]
        .concat(),
        vec![text("done"), stop(None)],
    ]);
    let setup = rig.setup(provider.clone(), hook.clone());
    rig.user_turn(&setup, "read it", InjectOptions::default())
        .await;

    let second = &provider.requests()[1];
    let notes = second
        .messages
        .iter()
        .filter(|m| m.role == Role::Note)
        .count();
    assert_eq!(notes, 1, "the repeat produced nothing");
    assert_eq!(
        hook.reasons(),
        [InjectReason::TurnStart, InjectReason::AfterTools]
    );
    // The hook was told about the batch that just ran.
    let seen = hook.seen.lock().unwrap();
    assert_eq!(seen[1].last_batch.len(), 1);
    assert_eq!(seen[1].last_batch[0].tool_use_id, "c1");
    assert_eq!(seen[1].last_batch[0].name, "read_file");
    assert!(seen[1].last_batch[0].paths[0].ends_with("a.txt"));
    assert_eq!(seen[1].turns_since_start, 1);
}

#[tokio::test]
async fn a_note_attached_to_a_call_lands_after_its_result() {
    let mut rig = Rig::new();
    let hook = NoteHook::new(|ctx| {
        ctx.last_batch
            .iter()
            .map(|call| {
                let mut spec = NoteSpec::new("lint", "a.txt has no lint errors.");
                spec.attach = Some(call.tool_use_id.clone());
                spec
            })
            .collect()
    });
    let provider = ScriptedProvider::streams(vec![
        [
            tool_call("c1", "read_file", r#"{"path":"a.txt"}"#),
            vec![stop(None)],
        ]
        .concat(),
        vec![text("done"), stop(None)],
    ]);
    let setup = rig.setup(provider.clone(), hook);
    rig.user_turn(&setup, "read it", InjectOptions::default())
        .await;

    let second = &provider.requests()[1];
    let roles: Vec<Role> = second.messages.iter().map(|m| m.role).collect();
    assert_eq!(roles, [Role::User, Role::Assistant, Role::Tool, Role::Note]);
    assert!(matches!(
        &second.messages[3].content[0],
        ContentBlock::Reminder { attach: Some(id), .. } if id == "c1"
    ));
}

#[tokio::test]
async fn queued_notes_go_with_the_next_request_and_a_wake_opens_with_them() {
    let mut rig = Rig::new();
    let queue = InjectQueue::new();
    let provider = ScriptedProvider::streams(vec![
        vec![text("first"), stop(None)],
        vec![text("the build is done"), stop(None)],
    ]);
    let setup = rig.setup(provider.clone(), Arc::new(crate::hooks::NoHooks));
    let options = || InjectOptions {
        queue: Some(queue.clone()),
        ..Default::default()
    };
    rig.user_turn(&setup, "build it", options()).await;
    assert_eq!(provider.calls(), 1);

    // A wake with nothing queued has nothing to say: no request.
    let outcome = rig
        .run(&setup, TurnInput::Wake(Vec::new()), options())
        .await;
    assert!(matches!(outcome, TurnOutcome::Completed { .. }));
    assert_eq!(provider.calls(), 1);

    queue.push(
        Note::core(NoteSpec::new("job.job_1", "The build finished.").kind("job")),
        true,
    );
    rig.run(&setup, TurnInput::Wake(Vec::new()), options())
        .await;
    assert_eq!(provider.calls(), 2);
    let wake = &provider.requests()[1];
    let last = wake.messages.last().unwrap();
    assert_eq!(last.role, Role::Note);
    assert_eq!(
        reminders(last),
        [(
            "core.job.job_1".to_string(),
            "The build finished.".to_string()
        )]
    );
    assert_eq!(wake.messages[wake.messages.len() - 2].role, Role::Assistant);
    assert!(queue.is_empty());
}

#[tokio::test]
async fn a_retried_request_costs_a_child_only_one_completed_turn() {
    let mut rig = Rig::new();
    let hook = NoteHook::new(|_| vec![NoteSpec::new("branch", "On branch main.")]);
    let provider = ScriptedProvider::new(vec![
        Script::SendFails(ProviderError::new(
            ProviderErrorKind::Fatal,
            "Anthropic returned HTTP 400: role 'system' is not supported on this model",
        )),
        Script::Stream(vec![text("ok"), stop(None)]),
    ]);
    let mut setup = rig.setup(provider.clone(), hook);
    setup.limits.max_turns = Some(1);
    let turns = Arc::new(std::sync::atomic::AtomicU32::new(0));
    let opts = RunTurnOptions {
        run_turns: Some(turns.clone()),
        ..Default::default()
    };
    let (tx, _) = tokio::sync::mpsc::unbounded_channel::<TurnEvent>();
    for task in ["first", "follow up"] {
        rig.session
            .messages
            .push(TranscriptMessage::user_text(task));
        let outcome = super::run_turn_with_options(
            &setup,
            &mut rig.session,
            &rig.store,
            tx.clone().into(),
            TurnInput::Continue,
            opts.clone(),
        )
        .await
        .unwrap();
        if task == "follow up" {
            assert!(matches!(outcome, TurnOutcome::Completed {
                stop_reason: rb_providers::StopReason::Other(label)
            } if label == "max_turns"));
        }
    }
    assert_eq!(provider.requests().len(), 2);
    assert_eq!(turns.load(std::sync::atomic::Ordering::Relaxed), 1);
}

#[tokio::test]
async fn a_model_that_refuses_system_messages_gets_its_notes_as_text_from_then_on() {
    let mut rig = Rig::new();
    rig.session.model_name = "claude-in-a-proxy".to_string();
    let hook = NoteHook::new(|_| vec![NoteSpec::new("branch", "On branch main.")]);
    let refusal = ProviderError::new(
        ProviderErrorKind::Fatal,
        "Anthropic returned HTTP 400: role 'system' is not supported on this model",
    );
    let provider = ScriptedProvider::new(vec![
        Script::SendFails(refusal),
        Script::Stream(vec![text("ok"), stop(None)]),
    ]);
    let setup = rig.setup(provider.clone(), hook);
    // The catalog does not know the model: system messages are tried.
    rig.user_turn(&setup, "hi", InjectOptions::default()).await;

    let requests = provider.requests();
    assert_eq!(requests.len(), 2, "sent once more after the refusal");
    assert_eq!(requests[0].note_render, NoteRender::System);
    assert_eq!(requests[1].note_render, NoteRender::Text);
    assert_eq!(
        rig.session.note_render.get("claude-in-a-proxy"),
        Some(&NoteRender::Text)
    );
    // The note was stored once and went out both times.
    assert_eq!(
        requests[1]
            .messages
            .iter()
            .filter(|m| m.role == Role::Note)
            .count(),
        1
    );
    let saved = rig.store.load(&rig.session.id).await.expect("load");
    assert_eq!(
        saved.note_render.get("claude-in-a-proxy"),
        Some(&NoteRender::Text)
    );
}

/// The refusal the way production reports it: every provider is wrapped in
/// [`RetryingProvider`], whose `send` never fails, so the 400 arrives as a
/// stream error before any content and the stream path has to do the
/// fallback.
#[tokio::test]
async fn a_system_role_refusal_reported_in_the_stream_switches_notes_to_text() {
    let mut rig = Rig::new();
    rig.session.model_name = "claude-in-a-proxy".to_string();
    let hook = NoteHook::new(|_| vec![NoteSpec::new("branch", "On branch main.")]);
    let refusal = ProviderError::new(
        ProviderErrorKind::Fatal,
        "Anthropic returned HTTP 400: role 'system' is not supported on this model",
    );
    let scripted = ScriptedProvider::new(vec![
        Script::SendFails(refusal),
        Script::Stream(vec![text("ok"), stop(None)]),
    ]);
    let provider = Arc::new(RetryingProvider::new(scripted.clone(), RetryPolicy::new(3)));
    let setup = rig.setup(provider, hook);
    // The catalog does not know the model: system messages are tried.
    rig.user_turn(&setup, "hi", InjectOptions::default()).await;

    let requests = scripted.requests();
    assert_eq!(
        requests.len(),
        2,
        "the fixed request goes again, exactly once"
    );
    assert_eq!(requests[0].note_render, NoteRender::System);
    assert_eq!(requests[1].note_render, NoteRender::Text);
    // The refusal is fatal, so the retrying provider passed it on at once:
    // the second request is the turn's fallback, not a provider retry.
    assert_eq!(
        rig.session.note_render.get("claude-in-a-proxy"),
        Some(&NoteRender::Text)
    );
    let saved = rig.store.load(&rig.session.id).await.expect("load");
    assert_eq!(
        saved.note_render.get("claude-in-a-proxy"),
        Some(&NoteRender::Text)
    );
}

/// A refusal that arrives after content cannot be fixed by sending again:
/// the text the user watched would be replayed. The error stands, the part
/// that arrived is kept, and the preference is untouched.
#[tokio::test]
async fn a_system_role_refusal_after_content_is_not_retried() {
    let mut rig = Rig::new();
    rig.session.model_name = "claude-in-a-proxy".to_string();
    let hook = NoteHook::new(|_| vec![NoteSpec::new("branch", "On branch main.")]);
    let refusal = ProviderError::new(
        ProviderErrorKind::Fatal,
        "Anthropic returned HTTP 400: role 'system' is not supported on this model",
    );
    let scripted = ScriptedProvider::new(vec![
        Script::Stream(vec![text("partial"), Err(refusal)]),
        Script::Stream(vec![text("ok"), stop(None)]),
    ]);
    let provider = Arc::new(RetryingProvider::new(scripted.clone(), RetryPolicy::new(3)));
    let setup = rig.setup(provider, hook);
    rig.session
        .messages
        .push(TranscriptMessage::user_text("hi"));
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<TurnEvent>();
    let result = super::run_turn_with_options(
        &setup,
        &mut rig.session,
        &rig.store,
        tx.into(),
        TurnInput::Continue,
        RunTurnOptions {
            tool_output_dir: rig.work.join("spill"),
            ..RunTurnOptions::default()
        },
    )
    .await;
    let err = result.expect_err("the refusal stands");
    assert!(format!("{err:#}").contains("role 'system' is not supported"));
    assert_eq!(scripted.calls(), 1, "no second request after content");
    assert_ne!(
        rig.session.note_render.get("claude-in-a-proxy"),
        Some(&NoteRender::Text)
    );
    assert!(
        rig.session
            .messages
            .iter()
            .any(|m| m.role == Role::Assistant)
    );
}

#[tokio::test]
async fn a_resumed_session_collects_its_first_notes_as_a_resume() {
    let mut rig = Rig::new();
    let hook = NoteHook::new(|_| Vec::new());
    let provider = ScriptedProvider::streams(vec![vec![text("ok"), stop(None)]]);
    let setup = rig.setup(provider, hook.clone());
    rig.user_turn(
        &setup,
        "hi",
        InjectOptions {
            resumed: true,
            ..Default::default()
        },
    )
    .await;
    assert_eq!(hook.reasons(), [InjectReason::Resume]);
}

/// A steer queue a test scripts: nothing at the first delivery point, then
/// one message.
#[derive(Debug)]
struct ScriptedSteer {
    message: Mutex<Option<crate::inject::SteerMessage>>,
    calls: std::sync::atomic::AtomicUsize,
    delivered: Mutex<Vec<String>>,
}

impl ScriptedSteer {
    fn new(message: crate::inject::SteerMessage) -> Arc<Self> {
        Arc::new(Self {
            message: Mutex::new(Some(message)),
            calls: Default::default(),
            delivered: Mutex::new(Vec::new()),
        })
    }

    fn options(self: &Arc<Self>) -> InjectOptions {
        InjectOptions {
            steer: Some(self.clone()),
            ..Default::default()
        }
    }
}

impl crate::inject::SteerQueue for ScriptedSteer {
    fn pending(&self) -> Vec<crate::inject::SteerMessage> {
        use std::sync::atomic::Ordering;
        // The first delivery point is the turn's start: the user typed
        // nothing yet.
        if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
            return Vec::new();
        }
        self.message.lock().unwrap().clone().into_iter().collect()
    }

    fn has_pending(&self) -> bool {
        self.calls.load(std::sync::atomic::Ordering::SeqCst) > 0
            && self.message.lock().unwrap().is_some()
    }

    fn delivered(&self, message_ids: &[String]) {
        self.delivered
            .lock()
            .unwrap()
            .extend_from_slice(message_ids);
        self.message.lock().unwrap().take();
    }
}

fn steer_message(id: &str, text: &str) -> crate::inject::SteerMessage {
    crate::inject::SteerMessage {
        message_id: id.to_string(),
        content: vec![ContentBlock::Text {
            text: text.to_string(),
        }],
        owner_text: None,
    }
}

#[tokio::test]
async fn a_steer_lands_after_the_tool_results_and_before_the_next_request() {
    let mut rig = Rig::new();
    let provider = ScriptedProvider::streams(vec![
        [
            tool_call("c1", "read_file", r#"{"path":"a.txt"}"#),
            vec![stop(None)],
        ]
        .concat(),
        vec![text("done"), stop(None)],
        vec![text("next task"), stop(None)],
    ]);
    let hook = NoteHook::new(|ctx| {
        // A note of the same request: it comes after the user's words.
        ctx.last_batch
            .iter()
            .map(|_| NoteSpec::new("lint", "a.txt is fine."))
            .collect()
    });
    let setup = rig.setup(provider.clone(), hook);
    let steer = ScriptedSteer::new(steer_message("steer-1", "use tabs"));
    let mut inject = steer.options();
    inject.caps = caps(true);
    rig.user_turn(&setup, "read it", inject).await;

    let second = &provider.requests()[1];
    let roles: Vec<Role> = second.messages.iter().map(|m| m.role).collect();
    assert_eq!(
        roles,
        [
            Role::User,
            Role::Assistant,
            Role::Tool,
            Role::User,
            Role::Note,
            Role::Note
        ]
    );
    assert_eq!(reminders(&second.messages[4]).len(), 1);
    assert_eq!(reminders(&second.messages[5]).len(), 1);
    assert!(reminders(&second.messages[5]).iter().any(|(key, text)| {
        key == "core.steering_context"
            && text.contains("continue the original task")
            && text.contains("stops, pauses, or replaces the task")
    }));
    assert!(matches!(
        &second.messages[5].content[0],
        ContentBlock::Reminder {
            lifetime: rb_schema::hook::NoteLifetime::Cleared,
            ..
        }
    ));
    assert!(reminders(&provider.requests()[0].messages[0]).is_empty());
    assert_eq!(second.messages[3].content.len(), 1);
    assert!(matches!(
        &second.messages[3].content[0],
        ContentBlock::Text { text } if text == "use tabs"
    ));
    // It is the user's message under the id it was admitted with, and the
    // queue is told only once the transcript holds it.
    let stored = rig
        .session
        .messages
        .iter()
        .find(|m| m.id == "steer-1")
        .expect("stored under its own id");
    assert_eq!(stored.role, Role::User);
    assert_eq!(*steer.delivered.lock().unwrap(), ["steer-1"]);
    let saved = rig.store.load(&rig.session.id).await.expect("load");
    assert!(saved.messages.iter().any(|m| m.id == "steer-1"));
    rig.user_turn(
        &setup,
        "a new task",
        InjectOptions {
            caps: caps(true),
            ..Default::default()
        },
    )
    .await;
    let next = &provider.requests()[2];
    assert!(next.note_clear_at);
    let steering_index = next
        .messages
        .iter()
        .position(|m| {
            reminders(m)
                .iter()
                .any(|(key, _)| key == "core.steering_context")
        })
        .expect("steer remains in saved history");
    assert!(rb_providers::model_text::note_is_spent(
        &next.messages,
        steering_index
    ));
    assert!(next.messages.last().is_some_and(|m| m.role == Role::User));
    assert!(
        rig.events.iter().any(|event| matches!(
            event,
            TurnEvent::MessageAdded { message } if message.id == "steer-1"
        )),
        "clients see the message arrive"
    );
}

#[tokio::test]
async fn a_steer_typed_while_the_last_answer_streams_follows_it_in_the_same_turn() {
    let mut rig = Rig::new();
    let provider = ScriptedProvider::streams(vec![
        vec![text("first answer"), stop(None)],
        vec![text("second answer"), stop(None)],
    ]);
    let setup = rig.setup(provider.clone(), Arc::new(crate::hooks::NoHooks));
    let steer = ScriptedSteer::new(steer_message("steer-1", "one more thing"));
    rig.user_turn(&setup, "hi", steer.options()).await;

    assert_eq!(provider.calls(), 2, "a second request in the same turn");
    let second = &provider.requests()[1];
    let roles: Vec<Role> = second.messages.iter().map(|m| m.role).collect();
    assert_eq!(roles, [Role::User, Role::Assistant, Role::User, Role::Note]);
    assert_eq!(reminders(&second.messages[3]).len(), 1);
    assert_eq!(reminders(&second.messages[3])[0].0, "core.steering_context");
    assert_eq!(*steer.delivered.lock().unwrap(), ["steer-1"]);
}

#[tokio::test]
async fn a_steer_already_in_the_transcript_is_not_stored_twice() {
    let mut rig = Rig::new();
    let provider = ScriptedProvider::streams(vec![
        [
            tool_call("c1", "read_file", r#"{"path":"a.txt"}"#),
            vec![stop(None)],
        ]
        .concat(),
        vec![text("done"), stop(None)],
    ]);
    let setup = rig.setup(provider.clone(), Arc::new(crate::hooks::NoHooks));
    // The daemon saved the message, then stopped before the queue forgot it.
    let mut twin = TranscriptMessage::user_text("use tabs");
    twin.id = "steer-1".to_string();
    rig.session
        .messages
        .push(TranscriptMessage::user_text("read it"));
    rig.session.messages.push(twin);
    let steer = ScriptedSteer::new(steer_message("steer-1", "use tabs"));
    rig.run(&setup, TurnInput::Continue, steer.options()).await;

    let count = rig
        .session
        .messages
        .iter()
        .filter(|m| m.id == "steer-1")
        .count();
    assert_eq!(count, 1);
    assert!(!rig.session.messages.iter().any(|m| {
        m.content.iter().any(
            |b| matches!(b, ContentBlock::Reminder { key, .. } if key == "core.steering_context"),
        )
    }));
    assert_eq!(*steer.delivered.lock().unwrap(), ["steer-1"]);
}

#[tokio::test]
async fn explicit_cancel_does_not_deliver_a_steer_or_call_the_model() {
    let mut rig = Rig::new();
    let provider = ScriptedProvider::streams(vec![vec![text("should not run"), stop(None)]]);
    let setup = rig.setup(provider.clone(), Arc::new(crate::hooks::NoHooks));
    setup.cancel.cancel();
    let steer = ScriptedSteer::new(steer_message("steer-1", "stop"));
    let outcome = rig.run(&setup, TurnInput::Continue, steer.options()).await;
    assert!(matches!(outcome, TurnOutcome::Cancelled));
    assert_eq!(provider.calls(), 0);
    assert_eq!(rig.session.messages.len(), 0);
}

#[tokio::test]
async fn injected_notes_see_the_current_permission_mode() {
    let mut rig = Rig::new();
    let mode = Arc::new(Mutex::new("dangerous".to_string()));
    let hook = NoteHook::new(|ctx| vec![NoteSpec::new("policy", ctx.mode.clone())]);
    let provider = ScriptedProvider::streams(vec![vec![text("ok"), stop(None)]]);
    let mut setup = rig.setup(provider.clone(), hook.clone());
    setup.mode = "dangerous".into();
    setup.live_mode = Some(Arc::new({
        let mode = mode.clone();
        move || mode.lock().unwrap().clone()
    }));
    *mode.lock().unwrap() = "plan".into();
    rig.user_turn(&setup, "hello", InjectOptions::default())
        .await;
    assert_eq!(hook.seen.lock().unwrap()[0].mode, "plan");
    let request = &provider.requests()[0];
    assert!(
        request
            .messages
            .iter()
            .flat_map(|m| &m.content)
            .any(|block| {
                matches!(block, ContentBlock::Reminder { text, .. } if text == "plan")
            })
    );
}
