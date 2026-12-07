//! An agent in-process, through the public API only: a scripted provider, a
//! gate, an ask policy, a session and a store, and no engine.

use rb_agent::agent::Agent;
use rb_agent::session::store::SessionStore;
use rb_agent::turn::{AskPolicy, ModelParams, TurnOutcome};
use rb_providers::StopReason;
use rb_providers::testing::{ScriptedProvider, stop, text, tool_call};
use rb_schema::event::TurnEvent;
use rb_schema::registry::{Grant, Layer, Origin, Replace};
use rb_schema::session::SessionRecord;
use rb_schema::transcript::{ContentBlock, UserInput};
use rb_tools::permissions::{
    PermissionEffect, PermissionEngine, PermissionMode, PermissionRegistry,
};
use rb_tools::read_file::ReadFileTool;
use rb_tools::{AllowAll, ToolGate, ToolRegistry, ToolSet};
use std::sync::{Arc, Mutex};
use tokio_util::sync::CancellationToken;

struct Fixture {
    _dir: tempfile::TempDir,
    work: std::path::PathBuf,
    outside: std::path::PathBuf,
    store: SessionStore,
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().expect("tempdir");
    let base = std::fs::canonicalize(dir.path()).expect("canonical");
    let work = base.join("work");
    let outside = base.join("outside");
    std::fs::create_dir(&work).unwrap();
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(outside.join("notes.txt"), "the notes").unwrap();
    Fixture {
        store: SessionStore::new(base.join("sessions")),
        _dir: dir,
        work,
        outside,
    }
}

/// The model reads a file outside the workspace, then answers.
fn provider(f: &Fixture) -> Arc<ScriptedProvider> {
    let args = serde_json::json!({ "path": f.outside.join("notes.txt") }).to_string();
    let mut first = tool_call("call-1", "read_file", &args);
    first.push(stop(None));
    ScriptedProvider::streams(vec![first, vec![text("done"), stop(None)]])
}

fn tools() -> ToolSet {
    let mut registry = ToolRegistry::new();
    registry
        .register(
            "read_file",
            Arc::new(ReadFileTool::new()),
            Origin::new(Layer::Builtin),
            Replace::No,
            Grant::Owner,
        )
        .expect("register");
    ToolSet::snapshot(&registry)
}

async fn run(f: &Fixture, agent: &Agent) -> (SessionRecord, Vec<TurnEvent>, TurnOutcome) {
    let mut session = SessionRecord::new("scripted", "m", &f.work.to_string_lossy());
    let mut run = agent.run(
        &mut session,
        &f.store,
        UserInput::text("read the notes"),
        CancellationToken::new(),
    );
    let mut events = Vec::new();
    while let Some(event) = run.next().await {
        events.push(event);
    }
    let outcome = run.finish().await.expect("turn");
    (session, events, outcome)
}

fn tool_result(session: &SessionRecord) -> (String, bool) {
    session
        .messages
        .iter()
        .flat_map(|m| m.content.iter())
        .find_map(|b| match b {
            ContentBlock::ToolResult {
                output, is_error, ..
            } => Some((output.clone(), *is_error)),
            _ => None,
        })
        .expect("a tool result")
}

#[tokio::test]
async fn an_agent_runs_a_turn_with_no_engine() {
    let f = fixture();
    let provider = provider(&f);
    let agent = Agent::builder()
        .provider(provider.clone())
        .model(ModelParams::new("m"))
        .tools(tools())
        .gate(Arc::new(AllowAll))
        .ask(AskPolicy::Deny)
        .build()
        .expect("agent");

    let (session, events, outcome) = run(&f, &agent).await;

    assert!(
        matches!(
            outcome,
            TurnOutcome::Completed {
                stop_reason: StopReason::EndTurn
            }
        ),
        "{outcome:?}"
    );
    // AllowAll opened the directory the call named.
    let (output, is_error) = tool_result(&session);
    assert!(!is_error && output.contains("the notes"), "{output}");
    assert!(events.iter().any(|e| matches!(
        e,
        TurnEvent::ToolExecuted { tool, .. } if tool == "read_file"
    )));
    // The user's message is the first event, as the engine announces it.
    assert!(matches!(&events[0], TurnEvent::MessageAdded { message }
        if message.content == UserInput::text("read the notes").into_blocks()));
    assert_eq!(provider.calls(), 2);
    let saved = f.store.load(&session.id).await.expect("saved");
    assert_eq!(saved.messages, session.messages);
}

/// A gate whose `regular` mode asks about every call.
fn asking_gate() -> Arc<dyn ToolGate> {
    let mut registry = PermissionRegistry::default();
    registry.register_mode(PermissionMode {
        name: "regular".to_string(),
        label: "Regular".to_string(),
        description: None,
        default_effect: PermissionEffect::Ask,
        rule_ids: Vec::new(),
        standing_allows: true,
        repo_programs: true,
        auto_review: None,
        honor_tool_defaults: true,
        launch_only: false,
        inherit_env: false,
    });
    Arc::new(PermissionEngine::new(Arc::new(Mutex::new(registry))))
}

fn asking_agent(f: &Fixture, ask: AskPolicy) -> Agent {
    Agent::builder()
        .provider(provider(f))
        .model(ModelParams::new("m"))
        .tools(tools())
        .gate(asking_gate())
        .ask(ask)
        .build()
        .expect("agent")
}

#[tokio::test]
async fn an_ask_under_the_deny_policy_reaches_the_model_as_a_denial() {
    let f = fixture();
    let (session, events, outcome) = run(&f, &asking_agent(&f, AskPolicy::Deny)).await;

    assert!(
        matches!(outcome, TurnOutcome::Completed { .. }),
        "{outcome:?}"
    );
    let (output, is_error) = tool_result(&session);
    assert!(is_error);
    assert!(output.contains("no one is present"), "{output}");
    assert!(
        events
            .iter()
            .any(|e| matches!(e, TurnEvent::ToolDenied { .. }))
    );
}

#[tokio::test]
async fn an_ask_under_the_pause_policy_pauses_the_turn() {
    let f = fixture();
    let (session, _, outcome) = run(&f, &asking_agent(&f, AskPolicy::Pause)).await;

    match outcome {
        TurnOutcome::AwaitingApproval { asks, held } => {
            assert_eq!(asks.len(), 1);
            assert_eq!(asks[0].pending.tool_use_id, "call-1");
            assert!(held.is_empty());
        }
        other => panic!("expected a pause, got {other:?}"),
    }
    assert!(
        !session
            .messages
            .iter()
            .flat_map(|m| m.content.iter())
            .any(|b| matches!(b, ContentBlock::ToolResult { .. }))
    );
}

#[tokio::test]
async fn an_ask_under_the_allow_policy_runs_with_what_an_approval_opens() {
    let f = fixture();
    let (session, _, outcome) = run(&f, &asking_agent(&f, AskPolicy::Allow)).await;

    assert!(
        matches!(outcome, TurnOutcome::Completed { .. }),
        "{outcome:?}"
    );
    let (output, is_error) = tool_result(&session);
    assert!(!is_error && output.contains("the notes"), "{output}");
}

// Regression: `--on-ask allow` answered a checkpoint's ask, which is the
// user's every time.
#[tokio::test]
async fn an_ask_of_a_checkpoint_under_the_allow_policy_is_denied() {
    let f = fixture();
    let mut registry = PermissionRegistry::default();
    registry.register_rule(rb_tools::permissions::PermissionRule {
        id: "rule.ask-every-call".to_string(),
        effect: PermissionEffect::Ask,
        matcher: rb_tools::permissions::RuleMatcher::default(),
        reason: Some("the user answers this one".to_string()),
        enabled: true,
    });
    registry.set_checkpoint("rule.ask-every-call", true);
    registry.register_mode(PermissionMode {
        name: "regular".to_string(),
        label: "Regular".to_string(),
        description: None,
        default_effect: PermissionEffect::Ask,
        rule_ids: vec!["rule.ask-every-call".to_string()],
        standing_allows: true,
        repo_programs: true,
        auto_review: None,
        honor_tool_defaults: true,
        launch_only: false,
        inherit_env: false,
    });
    let agent = Agent::builder()
        .provider(provider(&f))
        .model(ModelParams::new("m"))
        .tools(tools())
        .gate(Arc::new(PermissionEngine::new(Arc::new(Mutex::new(
            registry,
        )))))
        .ask(AskPolicy::Allow)
        .build()
        .expect("agent");
    let (session, _, outcome) = run(&f, &agent).await;
    assert!(
        matches!(outcome, TurnOutcome::Completed { .. }),
        "{outcome:?}"
    );
    let (output, is_error) = tool_result(&session);
    assert!(is_error, "{output}");
    assert!(
        output.contains("rule.ask-every-call is a checkpoint"),
        "{output}"
    );
    assert!(output.contains("the user answers this one"), "{output}");
}

#[tokio::test]
async fn an_agent_needs_a_gate() {
    let f = fixture();
    let built = Agent::builder()
        .provider(provider(&f))
        .model(ModelParams::new("m"))
        .build();
    assert!(built.is_err());
}

/// A hook that appends to the request, as `provider_request` allows.
struct Appender;

#[async_trait::async_trait]
impl rb_agent::hooks::Hooks for Appender {
    async fn provider_request(&self, draft: &mut rb_agent::hooks::RequestDraft<'_>) {
        draft.append_system("a rule from a hook");
        draft.append_user_text("a note from a hook");
    }
}

#[tokio::test]
async fn a_provider_request_hook_appends_and_the_prefix_stays() {
    let f = fixture();
    let provider = ScriptedProvider::streams(vec![vec![text("done"), stop(None)]]);
    let agent = Agent::builder()
        .provider(provider.clone())
        .model(ModelParams::new("m"))
        .gate(Arc::new(AllowAll))
        .hooks(Arc::new(Appender))
        .build()
        .expect("agent");

    run(&f, &agent).await;

    let request = &provider.requests()[0];
    let last_system = request.system.last().expect("a system block");
    assert_eq!(last_system.text, "a rule from a hook");
    assert!(
        !last_system.cache,
        "added text is not part of the cached prefix"
    );
    assert!(
        request.system.iter().rev().skip(1).any(|block| block.cache),
        "the blocks the loop built keep their cache marker"
    );
    let last = request.messages.last().expect("a message");
    assert!(matches!(
        &last.content[..],
        [ContentBlock::Text { text }] if text == "a note from a hook"
    ));
    // The first message is still the user's own.
    assert!(matches!(
        &request.messages[0].content[..],
        [ContentBlock::Text { text }] if text == "read the notes"
    ));
}

/// A hook that asks to go on after every turn.
struct AlwaysContinue(std::sync::Mutex<Vec<String>>);

#[async_trait::async_trait]
impl rb_agent::hooks::Hooks for AlwaysContinue {
    async fn turn_complete(
        &self,
        ctx: &rb_schema::hook::TurnEndCtx,
    ) -> rb_schema::hook::TurnEndDirective {
        self.0.lock().unwrap().push(ctx.stop_reason.clone());
        rb_schema::hook::TurnEndDirective::Continue {
            text: "go on".to_string(),
        }
    }
}

/// Only a turn the model ended by itself goes on. A cancel stands, however
/// much a hook wants more.
#[tokio::test]
async fn a_cancelled_turn_is_not_continued_by_a_hook() {
    let f = fixture();
    let provider = ScriptedProvider::streams(vec![vec![text("never"), stop(None)]]);
    let hook = Arc::new(AlwaysContinue(Default::default()));
    let agent = Agent::builder()
        .provider(provider.clone())
        .model(ModelParams::new("m"))
        .gate(Arc::new(AllowAll))
        .hooks(hook.clone())
        .build()
        .expect("agent");
    let cancel = CancellationToken::new();
    cancel.cancel();
    let mut session = SessionRecord::new("scripted", "m", &f.work.to_string_lossy());

    let mut run = agent.run(&mut session, &f.store, UserInput::text("hi"), cancel);
    while run.next().await.is_some() {}
    let outcome = run.finish().await.expect("turn");

    assert!(matches!(outcome, TurnOutcome::Cancelled), "{outcome:?}");
    assert_eq!(provider.calls(), 0);
    assert_eq!(
        *hook.0.lock().unwrap(),
        ["cancelled"],
        "told once, not continued"
    );
}

/// A turn that ends by itself is continued up to the cap and no further.
#[tokio::test]
async fn a_hook_that_always_continues_is_stopped_by_the_cap() {
    let f = fixture();
    let provider = ScriptedProvider::streams(
        (0..10)
            .map(|n| vec![text(&format!("answer {n}")), stop(None)])
            .collect(),
    );
    let hook = Arc::new(AlwaysContinue(Default::default()));
    let agent = Agent::builder()
        .provider(provider.clone())
        .model(ModelParams::new("m"))
        .gate(Arc::new(AllowAll))
        .hooks(hook.clone())
        .build()
        .expect("agent");

    let (_, _, outcome) = run(&f, &agent).await;

    assert!(
        matches!(outcome, TurnOutcome::Completed { .. }),
        "{outcome:?}"
    );
    let cap = rb_agent::turn::DEFAULT_MAX_CONTINUATIONS as usize;
    assert_eq!(provider.calls(), 1 + cap);
    assert_eq!(hook.0.lock().unwrap().len(), 1 + cap);
}

/// A host puts a note in front of the model between runs: it goes with the
/// next request, after the user's message, as the host's.
#[tokio::test]
async fn a_note_the_host_injects_goes_with_the_next_request() {
    let f = fixture();
    let provider = ScriptedProvider::streams(vec![vec![text("noted"), stop(None)]]);
    let agent = Agent::builder()
        .provider(provider.clone())
        .model(ModelParams::new("m"))
        .gate(Arc::new(AllowAll))
        .build()
        .expect("agent");
    agent.inject(rb_schema::hook::NoteSpec::new("deploy", "The deploy finished.").kind("deploy"));

    run(&f, &agent).await;

    let request = &provider.requests()[0];
    let last = request.messages.last().expect("a message");
    assert_eq!(last.role, rb_schema::transcript::Role::Note);
    assert!(matches!(
        &last.content[..],
        [ContentBlock::Reminder { source, key, text, .. }]
            if source == "host" && key == "host.deploy" && text == "The deploy finished."
    ));
}
