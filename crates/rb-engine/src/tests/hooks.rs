//! Hooks through the engine: every event fires on the paths the brief names
//! (the loop, the approval continuation, a child), the verdicts of hooks
//! change what runs, and the Lua and command producers merge with Rust hooks.
//!
//! A [`RecordingHooks`] installed on the engine is the Rust producer. It runs
//! first in every session, so what it records is what the loop told the hooks.

use super::tool_exec::{approval_request, approve_all};
use super::*;
use crate::testing::{
    FnProvider, HookScript, RecordingHooks, TestSession, fake_config,
    register_test_agent_with_tools, test_session_with_hooks, text, tool_calls,
};
use rb_agent::agents::ToolCapability;
use rb_providers::{ProviderEvent, ProviderEventStream, ProviderRequest, StopReason};
use rb_schema::hook::{
    CompactDirective, CompactReply, PatchChange, PromptSubmitResult, SpawnVerdict,
    ToolCheckVerdict, ToolResultPatch, ToolVerdict, TurnEndDirective,
};
use serde_json::json;

async fn session_with(
    hooks: &Arc<RecordingHooks>,
    provider: Arc<dyn Provider>,
    mode: &str,
    lua: &str,
) -> TestSession {
    test_session_with_hooks(fake_config(), provider, mode, lua, Some(hooks.clone())).await
}

/// The event names so far, leaving out the two that fire for every message
/// and every response.
fn core(hooks: &RecordingHooks) -> Vec<String> {
    hooks
        .names()
        .into_iter()
        .filter(|name| name != "message.added" && name != "usage.updated")
        .collect()
}

fn read_then_done() -> (Arc<FnProvider>, Arc<std::sync::Mutex<Vec<ProviderRequest>>>) {
    FnProvider::new(|call, _| match call {
        0 => tool_calls(&[("call-read", "read_file", json!({ "path": "note.txt" }))]),
        _ => text("done"),
    })
}

fn seed_note(s: &TestSession) {
    std::fs::write(s.work.join("note.txt"), "hello").expect("seed note");
}

// ---------------------------------------------------------------------------
// Every event, on the loop path
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_turn_on_the_loop_path_fires_its_events_in_order() {
    let hooks = RecordingHooks::new();
    let (provider, _) = read_then_done();
    let s = session_with(&hooks, provider, "regular", "").await;
    seed_note(&s);

    s.send("read the note", CancellationToken::new()).await;

    assert_eq!(
        core(&hooks),
        [
            "prompt.submit",
            "turn.start",
            "turn.step",
            "tool.check",
            "tool.call",
            "tool.result",
            "turn.step",
            "turn.complete",
        ]
    );

    let submit = &hooks.of("prompt.submit")[0];
    assert_eq!(submit["text"], "read the note");
    assert_eq!(submit["origin"], "client");

    let start = &hooks.of("turn.start")[0];
    let complete = &hooks.of("turn.complete")[0];
    assert_eq!(start["turn_id"], complete["turn_id"], "one turn, one id");
    assert_eq!(complete["stop_reason"], "end_turn");
    assert_eq!(complete["continuations"], 0);
    assert_eq!(complete["session_id"], s.id);

    let steps = hooks.of("turn.step");
    assert_eq!(steps[0]["step"], 1);
    assert_eq!(steps[0]["stop_reason"], "tool_use");
    assert_eq!(
        steps[0]["tool_calls"],
        json!([{"id": "call-read", "name": "read_file"}])
    );
    assert_eq!(steps[1]["step"], 2);
    assert_eq!(steps[1]["stop_reason"], "end_turn");

    let check = &hooks.of("tool.check")[0];
    assert_eq!(check["decision"], "allow");
    assert_eq!(check["tool"], "read_file");
    assert_eq!(check["category"], "read");
    assert_eq!(check["mode"], "regular");

    let call = &hooks.of("tool.call")[0];
    assert_eq!(call["tool_use_id"], "call-read");
    assert_eq!(call["input"], json!({"path": "note.txt"}));
    assert_eq!(call["approved"], false);
    assert_eq!(call["resources"][0]["access"], "read");
    assert!(
        call["resources"][0]["path"]
            .as_str()
            .is_some_and(|path| path.ends_with("note.txt"))
    );

    let result = &hooks.of("tool.result")[0];
    assert_eq!(result["output"], "1\thello");
    assert_eq!(result["is_error"], false);
    assert_eq!(result["truncated"], false);
    assert!(result["duration_ms"].is_u64());
    assert_eq!(result["modified_by"], json!([]));
}

/// A passive event fires for every message the transcript commits, with the
/// message's own index.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn message_added_fires_for_each_committed_message_with_its_index() {
    let hooks = RecordingHooks::new();
    let (provider, _) = read_then_done();
    let s = session_with(&hooks, provider, "regular", "").await;
    seed_note(&s);

    s.send("read the note", CancellationToken::new()).await;

    let added = hooks.of("message.added");
    let roles: Vec<&str> = added
        .iter()
        .map(|ctx| ctx["message"]["role"].as_str().unwrap())
        .collect();
    assert_eq!(roles, ["User", "Assistant", "Tool", "Assistant"]);
    let indexes: Vec<u64> = added
        .iter()
        .map(|ctx| ctx["index"].as_u64().unwrap())
        .collect();
    assert_eq!(indexes, [0, 1, 2, 3]);
    let session = s.handle.lock().await;
    for ctx in &added {
        let index = ctx["index"].as_u64().unwrap() as usize;
        assert_eq!(ctx["message"]["id"], json!(session.messages[index].id));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn usage_updated_carries_the_response_and_the_running_total() {
    let hooks = RecordingHooks::new();
    let (provider, _) = FnProvider::new(|_, _| {
        vec![
            ProviderEvent::TextDelta {
                text: "hi".to_string(),
            },
            ProviderEvent::MessageStop {
                stop_reason: StopReason::EndTurn,
                usage: Some(rb_providers::Usage {
                    input_tokens: 100,
                    output_tokens: 20,
                    ..rb_providers::Usage::default()
                }),
            },
        ]
    });
    let s = session_with(&hooks, provider, "regular", "").await;

    s.send("hello", CancellationToken::new()).await;

    let updated = &hooks.of("usage.updated")[0];
    assert_eq!(updated["turn"]["input_tokens"], 100);
    assert_eq!(updated["turn"]["output_tokens"], 20);
    assert_eq!(updated["session_total"]["input_tokens"], 100);
    assert_eq!(updated["context_tokens"], 120);
}

struct Retrying;

#[async_trait::async_trait]
impl Provider for Retrying {
    async fn send(&self, _request: ProviderRequest) -> Result<ProviderEventStream> {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let _ = tx.send(Ok(ProviderEvent::MessageStart));
        let _ = tx.send(Ok(ProviderEvent::Retry {
            attempt: 1,
            max_retries: 3,
            delay: std::time::Duration::from_millis(1),
            reason: "the provider is overloaded".to_string(),
            cause: rb_schema::event::RetryCause::Overloaded,
            status: None,
        }));
        let _ = tx.send(Ok(ProviderEvent::TextDelta {
            text: "late".to_string(),
        }));
        let _ = tx.send(Ok(ProviderEvent::MessageStop {
            stop_reason: StopReason::EndTurn,
            usage: None,
        }));
        Ok(Box::pin(rb_providers::ChannelStream::new(rx)))
    }
}

struct Failing;

#[async_trait::async_trait]
impl Provider for Failing {
    async fn send(&self, _request: ProviderRequest) -> Result<ProviderEventStream> {
        Err(rb_providers::error::ProviderError::new(
            rb_providers::error::ProviderErrorKind::Fatal,
            "the key was refused",
        )
        .into())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_retried_request_is_a_retryable_turn_error() {
    let hooks = RecordingHooks::new();
    let s = session_with(&hooks, Arc::new(Retrying), "regular", "").await;

    s.send("hello", CancellationToken::new()).await;

    let errors = hooks.of("turn.error");
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0]["code"], "retry");
    assert_eq!(errors[0]["retryable"], true);
    assert_eq!(errors[0]["attempt"], 1);
    assert_eq!(errors[0]["message"], "the provider is overloaded");
    assert_eq!(hooks.of("turn.complete")[0]["stop_reason"], "end_turn");
}

/// An error ends the turn on a path of its own, and `turn.complete` still
/// fires for it, with the error. A hook cannot keep such a turn going.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_request_fires_turn_error_and_turn_complete() {
    let hooks = RecordingHooks::answering(HookScript {
        end: [TurnEndDirective::Continue {
            text: "try again".to_string(),
        }]
        .into(),
        ..HookScript::default()
    });
    let s = session_with(&hooks, Arc::new(Failing), "regular", "").await;
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();

    let result = s
        .app
        .clone()
        .send_message(
            &s.id,
            vec![ContentBlock::Text {
                text: "hello".to_string(),
            }],
            tx,
            CancellationToken::new(),
        )
        .await;

    assert!(result.is_err());
    let errors = hooks.of("turn.error");
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0]["code"], "fatal");
    assert_eq!(errors[0]["retryable"], false);
    assert!(errors[0]["message"].as_str().unwrap().contains("refused"));
    let complete = hooks.of("turn.complete");
    assert_eq!(complete.len(), 1, "an error is not continued");
    assert_eq!(complete[0]["stop_reason"], "error");
    assert_eq!(complete[0]["error"]["code"], "fatal");
}

// ---------------------------------------------------------------------------
// The approval continuation
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_approval_continuation_fires_the_same_events_for_the_call_it_runs() {
    let hooks = RecordingHooks::new();
    let (provider, _) = FnProvider::new(|call, _| match call {
        0 => tool_calls(&[("call-shell", "shell", json!({ "command": "echo approved" }))]),
        _ => text("done"),
    });
    let s = session_with(&hooks, provider, "regular", "").await;

    let events = s.send("go", CancellationToken::new()).await;
    let (items, _) = approval_request(&events).expect("the shell call needs approval");

    // Paused: the check asked, the request was announced, and nothing ran.
    assert_eq!(
        core(&hooks),
        [
            "prompt.submit",
            "turn.start",
            "turn.step",
            "tool.check",
            "approval.requested",
            "turn.complete",
        ]
    );
    let check = &hooks.of("tool.check")[0];
    assert_eq!(check["decision"], "ask");
    assert_eq!(check["command"]["program"], "echo");
    let requested = &hooks.of("approval.requested")[0];
    assert_eq!(requested["items"][0]["tool"], "shell");
    assert_eq!(requested["items"][0]["tool_use_id"], "call-shell");
    assert_eq!(requested["items"][0]["category"], "execute");
    assert_eq!(
        hooks.of("turn.complete")[0]["stop_reason"],
        "approval_needed"
    );

    let (result, _) = s.answer(approve_all(items)).await;
    result.expect("handle_batch_approval");

    let after: Vec<String> = core(&hooks).into_iter().skip(6).collect();
    assert_eq!(
        after,
        [
            "approval.resolved",
            "turn.start",
            "tool.call",
            "tool.result",
            "turn.step",
            "turn.complete",
        ]
    );
    let resolved = &hooks.of("approval.resolved")[0];
    assert_eq!(resolved["items"][0]["tool_use_id"], "call-shell");
    assert_eq!(resolved["items"][0]["decision"], "approved");
    assert_eq!(resolved["items"][0]["scope"], "once");
    let call = &hooks.of("tool.call")[0];
    assert_eq!(call["approved"], true, "the call passed an approval");
    assert_eq!(hooks.of("tool.result")[0]["tool"], "shell");
    assert_eq!(hooks.of("turn.complete")[1]["stop_reason"], "end_turn");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_denied_batch_resolves_and_ends_the_turn_as_denied() {
    let hooks = RecordingHooks::new();
    let (provider, _) = FnProvider::new(|call, _| match call {
        0 => tool_calls(&[("call-shell", "shell", json!({ "command": "echo no" }))]),
        _ => text("done"),
    });
    let s = session_with(&hooks, provider, "regular", "").await;
    let events = s.send("go", CancellationToken::new()).await;
    let (items, _) = approval_request(&events).expect("ask");
    let decisions = items
        .iter()
        .map(|item| (item.approval_id.clone(), ApprovalDecision::deny()))
        .collect();

    let (result, _) = s.answer(decisions).await;
    result.expect("handle_batch_approval");

    let resolved = &hooks.of("approval.resolved")[0];
    assert_eq!(resolved["items"][0]["decision"], "denied");
    assert!(hooks.of("tool.call").is_empty(), "a denied call never runs");
    let complete = hooks.of("turn.complete");
    assert_eq!(complete.last().unwrap()["stop_reason"], "denied");
    // The denied call is answered in the transcript, and the hooks hear of it.
    let results = hooks
        .of("message.added")
        .into_iter()
        .filter(|ctx| ctx["message"]["role"] == "Tool")
        .count();
    assert_eq!(results, 1);
}

// ---------------------------------------------------------------------------
// A child
// ---------------------------------------------------------------------------

async fn spawn_reader(
    hooks: &Arc<RecordingHooks>,
) -> (TestSession, Result<rb_agent::agents::SpawnResult>) {
    let (provider, _) = FnProvider::new(|call, request| {
        // The parent never asks the model anything in this test: only the
        // child's requests reach the provider. Its first answer reads a file.
        let _ = request;
        match call {
            0 => tool_calls(&[("child-read", "read_file", json!({ "path": "note.txt" }))]),
            _ => text("child done"),
        }
    });
    // The parent is unlocked, so `dangerous` is a mode it could be asked for.
    let s = crate::testing::test_session_with_hooks_unlocked(
        fake_config(),
        provider,
        "regular",
        "",
        Some(hooks.clone()),
    )
    .await;
    seed_note(&s);
    register_test_agent_with_tools(&s.app, &s.id, "reader", ToolCapability::All).await;
    let request = rb_agent::agents::SpawnRequest {
        write_refusals: Default::default(),
        parent_session_id: s.id.clone(),
        agent: "reader".into(),
        task: "read the note".into(),
        title: None,
        cwd: s.work.clone(),
        mode_override: Some("dangerous".into()),
        provider_override: None,
        model_override: None,
        effort: None,
        surface: rb_agent::agents::SpawnSurface::Inline,
        workspace_roots: Vec::new(),
        parent_tool_use_id: None,
        output_schema: None,
        isolation: None,
    };
    let result = s.app.clone().spawn_child(request).await;
    (s, result)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_child_fires_its_own_events_and_the_spawn_events_around_them() {
    let hooks = RecordingHooks::new();
    let (s, result) = spawn_reader(&hooks).await;
    let result = result.expect("spawn_child");
    assert_eq!(result.output, "child done");

    assert_eq!(
        core(&hooks),
        [
            "agent.spawn",
            "session.start",
            "turn.start",
            "turn.step",
            "tool.check",
            "tool.call",
            "tool.result",
            "turn.step",
            "turn.complete",
            // The child's session ends with its run, then the parent hears
            // how the run ended.
            "session.end",
            "agent.finish",
        ]
    );
    let spawn = &hooks.of("agent.spawn")[0];
    assert_eq!(spawn["session_id"], s.id, "the parent's id");
    assert_eq!(spawn["agent"], "reader");
    assert_eq!(spawn["task"], "read the note");
    // The request asked for `dangerous`, which the unlocked parent has. A
    // child never runs in a mode more permissive than its parent's, so it
    // runs in the parent's.
    assert_eq!(spawn["mode"], "regular");
    assert_eq!(spawn["depth"], 1);
    assert_eq!(spawn["child_session_id"], result.child_session_id);

    let start = &hooks.of("session.start")[0];
    assert_eq!(start["session_id"], result.child_session_id);
    assert_eq!(start["source"], "child");
    assert_eq!(start["agent"], "reader");
    assert_eq!(start["parent_session_id"], s.id);

    // The child's loop fires the same events, for the child's session.
    for name in [
        "turn.start",
        "tool.check",
        "tool.call",
        "tool.result",
        "turn.complete",
    ] {
        let ctx = &hooks.of(name)[0];
        assert_eq!(ctx["session_id"], result.child_session_id, "{name}");
    }
    assert_eq!(hooks.of("tool.call")[0]["agent"], "reader");
    assert_eq!(hooks.of("turn.start")[0]["origin"], "child");

    let finish = &hooks.of("agent.finish")[0];
    assert_eq!(finish["session_id"], s.id);
    assert_eq!(finish["child_session_id"], result.child_session_id);
    assert_eq!(finish["status"], "ok");
    assert_eq!(finish["text"], "child done");
    let first = &hooks.of("message.added")[0];
    assert_eq!(first["session_id"], result.child_session_id);
    assert_eq!(
        first["message"]["role"], "User",
        "the task is the first message"
    );
    let end = &hooks.of("session.end")[0];
    assert_eq!(end["session_id"], result.child_session_id);
    assert_eq!(end["reason"], "child_done");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hook_can_refuse_a_spawn_before_anything_is_registered() {
    let hooks = RecordingHooks::answering(HookScript {
        spawn: Some(SpawnVerdict::Deny {
            reason: "no children today".to_string(),
        }),
        ..HookScript::default()
    });
    let (s, result) = spawn_reader(&hooks).await;

    let err = result.expect_err("the spawn is refused");
    assert!(err.to_string().contains("no children today"), "{err}");
    assert_eq!(core(&hooks), ["agent.spawn"], "nothing else fired");
    // Only the parent is registered.
    assert_eq!(s.app.sessions.runtimes().await.len(), 1);
}

// ---------------------------------------------------------------------------
// Verdicts that change what runs
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_blocked_prompt_is_not_stored_and_runs_no_turn() {
    let hooks = RecordingHooks::answering(HookScript {
        prompt: Some(PromptSubmitResult::Block {
            reason: "no secrets in prompts".to_string(),
        }),
        ..HookScript::default()
    });
    let (provider, requests) = FnProvider::new(|_, _| text("never"));
    let s = session_with(&hooks, provider, "regular", "").await;

    let events = s
        .send("my password is hunter2", CancellationToken::new())
        .await;

    assert!(
        requests.lock().unwrap().is_empty(),
        "the model is not asked"
    );
    assert!(
        s.handle.lock().await.messages.is_empty(),
        "nothing is stored"
    );
    assert_eq!(core(&hooks), ["prompt.submit"]);
    assert!(events.iter().any(|event| matches!(
        event,
        ServerEvent::Error { message, .. } if message.contains("no secrets in prompts")
    )));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_check_hook_tightens_a_decision_and_never_loosens_one() {
    // An allowed read becomes an ask.
    let hooks = RecordingHooks::answering(HookScript {
        check: Some(ToolCheckVerdict::Ask {
            reason: "reads need a look".to_string(),
        }),
        ..HookScript::default()
    });
    let (provider, _) = read_then_done();
    let s = session_with(&hooks, provider, "regular", "").await;
    seed_note(&s);
    let events = s.send("go", CancellationToken::new()).await;
    let (items, _) = approval_request(&events).expect("the hook made the read ask");
    assert_eq!(items[0].tool_name, "read_file");
    assert!(
        items[0].reason.contains("reads need a look"),
        "{}",
        items[0].reason
    );
    assert!(hooks.of("tool.call").is_empty(), "held until approved");

    // An allowed read becomes a denial, and the model is told why.
    let hooks = RecordingHooks::answering(HookScript {
        check: Some(ToolCheckVerdict::Deny {
            reason: "reads are off".to_string(),
        }),
        ..HookScript::default()
    });
    let (provider, _) = read_then_done();
    let s = session_with(&hooks, provider, "regular", "").await;
    seed_note(&s);
    s.send("go", CancellationToken::new()).await;
    assert_eq!(
        s.result_of("call-read").await,
        ("reads are off".to_string(), true)
    );

    // `allow` is not a value: a hook cannot clear a deny. The shell rule of
    // the `plan` mode denies a write; a Keep verdict leaves it standing.
    let hooks = RecordingHooks::new();
    let (provider, _) = FnProvider::new(|call, _| match call {
        0 => tool_calls(&[("w", "write_file", json!({"path": "x.txt", "content": "x"}))]),
        _ => text("done"),
    });
    let s = session_with(&hooks, provider, "plan", "").await;
    s.send("go", CancellationToken::new()).await;
    assert!(!s.work.join("x.txt").exists());
    assert_eq!(hooks.of("tool.check")[0]["decision"], "deny");
    assert!(hooks.of("tool.call").is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn auto_hook_ask_preserves_an_explicit_checkpoint_on_both_paths() {
    for served in [false, true] {
        let hooks = RecordingHooks::answering(HookScript {
            check: Some(ToolCheckVerdict::Ask {
                reason: "explicit checkpoint".into(),
            }),
            ..HookScript::default()
        });
        let (provider, requests) = FnProvider::new(move |call, _| {
            if !served && call == 0 {
                tool_calls(&[(
                    "write",
                    "write_file",
                    json!({"path":"new.txt", "content":"ok"}),
                )])
            } else {
                text(r#"{"decision":"allow","reason":"requested"}"#)
            }
        });
        let s = session_with(&hooks, provider, "auto", "").await;
        if served {
            // Admit genuine owner intent, as an ordinary completed turn does.
            let mut record = s.handle.lock().await;
            let message = rb_schema::transcript::TranscriptMessage::user_text("write new.txt");
            record.owner_inputs.push(rb_schema::session::OwnerInput {
                message_id: message.id.clone(),
                text: "write new.txt".into(),
            });
            record.messages.push(message);
            drop(record);
            let bus = s.app.get_bus(&s.id).await.unwrap();
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            let _attached = bus.attach(tx);
            let cancel = CancellationToken::new();
            let pending = s.app.call_served_tool(
                &s.id,
                ServedCall {
                    name: "write_file".into(),
                    arguments: json!({"path":"new.txt", "content":"ok"}),
                    tool_use_id: None,
                },
                cancel.clone(),
                Arc::new(|_| {}),
            );
            tokio::pin!(pending);
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    tokio::select! {
                        result = &mut pending => panic!("checkpoint bypassed: {result:?}"),
                        event = rx.recv() => {
                            let events = event.unwrap().to_server_events();
                            if let Some((items, _)) = approval_request(&events) {
                                assert!(items[0].reason.starts_with("Auto review skipped: "));
                                assert!(items[0].reason.contains("explicit permission checkpoint"));
                                assert!(items[0].reason.ends_with("Permission: explicit checkpoint"));
                                break;
                            }
                        }
                    }
                }
            })
            .await
            .unwrap();
            cancel.cancel();
            pending.await.unwrap();
        } else {
            let events = s.send("write new.txt", CancellationToken::new()).await;
            let (items, _) = approval_request(&events).expect("hook checkpoint");
            assert!(items[0].reason.starts_with("Auto review skipped: "));
            assert!(items[0].reason.contains("explicit permission checkpoint"));
            assert!(items[0].reason.ends_with("Permission: explicit checkpoint"));
        }
        assert_eq!(
            requests.lock().unwrap().len(),
            usize::from(!served),
            "classifier must not be invoked"
        );
        assert!(!s.work.join("new.txt").exists());
        assert!(hooks.of("tool.call").is_empty());
        // Auto mode's rules allow a workspace write, so the hook sees the
        // gate's allow and tightens it into the checkpoint ask.
        assert_eq!(hooks.of("tool.check")[0]["decision"], "allow");
        let audits = s.app.store.entries(&s.id);
        assert!(audits.iter().any(|entry| entry.kind == "auto_review"
            && entry.data["decision"] == "skipped"
            && entry.data["reason"] == "explicit_checkpoint"));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_call_hook_can_deny_supply_a_result_or_rewrite_the_input() {
    // Deny: the reason is the result, and the tool does not run.
    let hooks = RecordingHooks::answering(HookScript {
        call: Some(ToolVerdict::Deny {
            reason: "not today".to_string(),
        }),
        ..HookScript::default()
    });
    let (provider, _) = read_then_done();
    let s = session_with(&hooks, provider, "regular", "").await;
    seed_note(&s);
    s.send("go", CancellationToken::new()).await;
    assert_eq!(
        s.result_of("call-read").await,
        ("not today".to_string(), true)
    );
    assert!(
        hooks.of("tool.result").is_empty(),
        "a refused call has no result hook"
    );

    // A supplied result: the tool does not run, and the result hooks see it.
    let hooks = RecordingHooks::answering(HookScript {
        call: Some(ToolVerdict::Replace {
            output: "cached".to_string(),
            is_error: false,
        }),
        ..HookScript::default()
    });
    let (provider, _) = FnProvider::new(|call, _| match call {
        0 => tool_calls(&[("c", "shell", json!({"command": "touch ran"}))]),
        _ => text("done"),
    });
    let s = session_with(&hooks, provider, "dangerous", "").await;
    s.send("go", CancellationToken::new()).await;
    assert_eq!(s.result_of("c").await, ("cached".to_string(), false));
    assert!(
        !s.work.join("ran").exists(),
        "the shell command did not run"
    );
    assert_eq!(hooks.of("tool.result")[0]["output"], "cached");

    // A rewritten input is what runs.
    let hooks = RecordingHooks::answering(HookScript {
        call: Some(ToolVerdict::Rewrite {
            input: json!({"command": "touch rewritten"}),
        }),
        ..HookScript::default()
    });
    let (provider, _) = FnProvider::new(|call, _| match call {
        0 => tool_calls(&[("c", "shell", json!({"command": "touch original"}))]),
        _ => text("done"),
    });
    let s = session_with(&hooks, provider, "dangerous", "").await;
    s.send("go", CancellationToken::new()).await;
    assert!(s.work.join("rewritten").exists());
    assert!(!s.work.join("original").exists());
    // The result records what ran, and who changed it.
    let session = s.handle.lock().await;
    let (recorded, modified_by) = session
        .messages
        .iter()
        .flat_map(|m| m.content.iter())
        .find_map(|block| match block {
            ContentBlock::ToolResult {
                input, modified_by, ..
            } => Some((input.clone(), modified_by.clone())),
            _ => None,
        })
        .expect("a tool result");
    assert_eq!(recorded, Some(json!({"command": "touch rewritten"})));
    assert_eq!(modified_by, ["host"]);
}

/// Every change a hook makes is marked on the stored result and announced,
/// so a reader can tell a result a hook touched from the tool's own.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hooks_change_is_marked_on_the_result_and_announced() {
    let hooks = RecordingHooks::answering(HookScript {
        call: Some(ToolVerdict::Rewrite {
            input: json!({"path": "note.txt"}),
        }),
        patch: Some(ToolResultPatch {
            append: Some("x\n".repeat(1_500)),
            is_error: Some(false),
            owners: vec!["auditor".to_string()],
            ..ToolResultPatch::default()
        }),
        ..HookScript::default()
    });
    let (provider, requests) = read_then_done();
    let s = session_with(&hooks, provider, "regular", "").await;
    seed_note(&s);

    let events = s.send("go", CancellationToken::new()).await;

    let session = s.handle.lock().await;
    let (output, modified_by) = session
        .messages
        .iter()
        .flat_map(|m| m.content.iter())
        .find_map(|block| match block {
            ContentBlock::ToolResult {
                output,
                modified_by,
                ..
            } => Some((output.clone(), modified_by.clone())),
            _ => None,
        })
        .expect("a tool result");
    // The rewrite is the host's, the patch the auditor's.
    assert_eq!(modified_by, ["host", "auditor"]);
    // What a hook appends says whose it is and is capped at a line.
    let appended = output.split_once("\n[host] ").expect("framed").1;
    assert!(appended.chars().count() < 2_100, "{}", appended.len());
    assert!(appended.ends_with("[cut: the hook appended 2999 characters]"));
    drop(session);
    let patched: Vec<(String, String, PatchChange)> = events
        .iter()
        .filter_map(|event| match event {
            ServerEvent::HookPatched {
                event,
                owner,
                change,
                ..
            } => Some((event.clone(), owner.clone(), *change)),
            _ => None,
        })
        .collect();
    assert_eq!(
        patched,
        [
            (
                "tool.call".to_string(),
                "host".to_string(),
                PatchChange::Input
            ),
            (
                "tool.result".to_string(),
                "auditor".to_string(),
                PatchChange::Append
            ),
            (
                "tool.result".to_string(),
                "auditor".to_string(),
                PatchChange::IsError
            ),
        ]
    );
    // The marks stay off what the provider is sent.
    let request = requests.lock().unwrap()[1].clone();
    let body = rb_providers::anthropic::anthropic_transform(&request, "claude-opus-5-5", None);
    assert!(!body.to_string().contains("auditor"));
}

/// A rewritten input goes back through the gate. One the gate would ask about
/// is refused, because the user approved another input.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rewritten_input_is_judged_again() {
    let outside = TestDir::new();
    std::fs::write(outside.join("secret.txt"), "secret").expect("seed");
    let hooks = RecordingHooks::answering(HookScript {
        call: Some(ToolVerdict::Rewrite {
            input: json!({"path": outside.join("secret.txt")}),
        }),
        ..HookScript::default()
    });
    let (provider, _) = read_then_done();
    let s = session_with(&hooks, provider, "regular", "").await;
    seed_note(&s);

    s.send("go", CancellationToken::new()).await;

    let (output, is_error) = s.result_of("call-read").await;
    assert!(is_error);
    assert!(
        output.contains("needs approval") && output.contains("did not run"),
        "{output}"
    );
    assert!(!output.contains("secret"), "the file was not read");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn result_hooks_patch_the_output_and_annotations_stay_off_the_transcript() {
    let hooks = RecordingHooks::answering(HookScript {
        patch: Some(ToolResultPatch {
            append: Some("[checked]".to_string()),
            annotation: Some("for the user only".to_string()),
            owners: vec!["rust".to_string()],
            ..ToolResultPatch::default()
        }),
        ..HookScript::default()
    });
    let (provider, requests) = read_then_done();
    let s = session_with(&hooks, provider, "regular", "").await;
    seed_note(&s);

    let events = s.send("go", CancellationToken::new()).await;

    assert_eq!(
        s.result_of("call-read").await,
        ("1\thello\n[host] [checked]".to_string(), false)
    );
    // The model's next request carries the patched result and no annotation.
    let second = requests.lock().unwrap()[1].clone();
    let sent = format!("{:?}", second.messages);
    assert!(sent.contains("[checked]"));
    assert!(!sent.contains("for the user only"));
    // The user sees the annotation.
    assert!(events.iter().any(|event| matches!(
        event,
        ServerEvent::MessageAdded { message }
            if message.content.iter().any(|block| matches!(
                block,
                ContentBlock::Text { text } if text == "for the user only"
            ))
    )));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_turn_complete_hook_can_keep_the_turn_going_up_to_the_cap() {
    let keep_going = |n: usize| {
        (0..n)
            .map(|i| TurnEndDirective::Continue {
                text: format!("continue {i}"),
            })
            .collect()
    };
    // Two rounds: the hook asks once, then lets the turn end.
    let hooks = RecordingHooks::answering(HookScript {
        end: keep_going(1),
        ..HookScript::default()
    });
    let (provider, requests) = FnProvider::new(|call, _| text(&format!("answer {call}")));
    let s = session_with(&hooks, provider, "regular", "").await;
    s.send("go", CancellationToken::new()).await;
    assert_eq!(requests.lock().unwrap().len(), 2);
    // The hook's text opens the next step as a note of the harness.
    let last = requests.lock().unwrap()[1]
        .messages
        .last()
        .cloned()
        .expect("a message");
    assert_eq!(last.role, Role::Note);
    assert!(matches!(
        &last.content[..],
        [ContentBlock::Reminder { kind, text, .. }] if kind == "continue" && text == "continue 0"
    ));
    let complete = hooks.of("turn.complete");
    assert_eq!(complete.len(), 2);
    assert_eq!(complete[0]["continuations"], 0);
    assert_eq!(complete[1]["continuations"], 1);

    // A hook that never stops is stopped by the cap: the default is three.
    let hooks = RecordingHooks::answering(HookScript {
        end: keep_going(50),
        ..HookScript::default()
    });
    let (provider, requests) = FnProvider::new(|call, _| text(&format!("answer {call}")));
    let s = session_with(&hooks, provider, "regular", "").await;
    s.send("go", CancellationToken::new()).await;
    assert_eq!(
        requests.lock().unwrap().len(),
        4,
        "one answer and three more"
    );
    assert_eq!(hooks.of("turn.complete").len(), 4);
}

// ---------------------------------------------------------------------------
// Lua and Rust producers together
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lua_handlers_bind_the_new_events_and_the_old_names_still_work() {
    let hooks = RecordingHooks::new();
    let lua = r#"
local function log(line)
  local f = assert(io.open(rb_hook_log, "a"))
  f:write(line, "\n")
  f:close()
end
rb.on("tool.check", function(ctx)
  log("check " .. ctx.tool .. " " .. ctx.decision)
end)
rb.on("tool.call", function(ctx)
  log("call " .. ctx.tool .. " " .. ctx.input.path .. " approved=" .. tostring(ctx.approved))
end)
rb.on("tool.result", function(ctx)
  log("result " .. ctx.output)
  return { append = "[lua]" }
end)
rb.on("turn.complete", function(ctx)
  log("complete " .. ctx.stop_reason)
end)
rb.on("message.added", function(ctx)
  log("added " .. ctx.index .. " " .. ctx.message.role)
end)
"#;
    let log = scratch_dir().join("lua-hooks.log");
    let lua = format!("rb_hook_log = {:?}\n{lua}", log.to_string_lossy());
    let (provider, _) = read_then_done();
    let s = session_with(&hooks, provider, "regular", &lua).await;
    seed_note(&s);

    s.send("go", CancellationToken::new()).await;
    s.app
        .get_runtime(&s.id)
        .await
        .expect("runtime")
        .hooks
        .settle()
        .await;

    let lines: Vec<String> = std::fs::read_to_string(&log)
        .expect("the handlers logged")
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(
        lines
            .iter()
            .filter(|l| !l.starts_with("added"))
            .cloned()
            .collect::<Vec<_>>(),
        [
            "check read_file allow",
            "call read_file note.txt approved=false",
            "result 1\thello",
            "complete end_turn",
        ]
    );
    let added: Vec<&String> = lines.iter().filter(|l| l.starts_with("added")).collect();
    assert_eq!(added.len(), 4);
    assert_eq!(added[0], "added 0 User");
    // The old hooks of the harness fired beside them.
    assert_eq!(
        s.hook_lines(),
        [
            "tool.call read_file call-read",
            "tool.result read_file call-read success",
            "turn.complete end_turn",
        ]
    );
    // The Lua handler's patch is in the result the model got.
    assert_eq!(
        s.result_of("call-read").await,
        ("1\thello\n[user] [lua]".to_string(), false)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rust_deny_runs_before_lua_and_stops_it() {
    let hooks = RecordingHooks::answering(HookScript {
        call: Some(ToolVerdict::Deny {
            reason: "rust says no".to_string(),
        }),
        ..HookScript::default()
    });
    let (provider, _) = read_then_done();
    let log = scratch_dir().join("lua-order.log");
    let lua = format!(
        r#"rb.on("tool.call", function() local f = io.open({:?}, "a"); f:write("lua ran"); f:close() end)"#,
        log.to_string_lossy()
    );
    let s = session_with(&hooks, provider, "regular", &lua).await;
    seed_note(&s);

    s.send("go", CancellationToken::new()).await;

    assert_eq!(
        s.result_of("call-read").await,
        ("rust says no".to_string(), true)
    );
    assert!(!log.exists(), "the Lua handler never ran");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lua_guard_that_errors_denies_the_call() {
    let hooks = RecordingHooks::new();
    let (provider, _) = read_then_done();
    let lua = r#"
rb.on("tool.call", function(ctx) error("the guard broke") end, { guard = true, match = { tool = "read_file" } })
"#;
    let s = session_with(&hooks, provider, "regular", lua).await;
    seed_note(&s);

    s.send("go", CancellationToken::new()).await;

    let (output, is_error) = s.result_of("call-read").await;
    assert!(is_error);
    assert!(output.contains("the guard broke"), "{output}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lua_check_handler_can_raise_an_ask() {
    let hooks = RecordingHooks::new();
    let (provider, _) = read_then_done();
    let lua = r#"rb.on("tool.check", function(ctx) return { ask = "lua wants to see this" } end)"#;
    let s = session_with(&hooks, provider, "regular", lua).await;
    seed_note(&s);

    let events = s.send("go", CancellationToken::new()).await;

    let (items, _) = approval_request(&events).expect("the read asks");
    assert!(
        items[0].reason.contains("lua wants to see this"),
        "{}",
        items[0].reason
    );
}

// ---------------------------------------------------------------------------
// Compaction
// ---------------------------------------------------------------------------

async fn long_session(hooks: &Arc<RecordingHooks>, provider: Arc<dyn Provider>) -> TestSession {
    long_session_with(hooks, provider, "").await
}

async fn long_session_with(
    hooks: &Arc<RecordingHooks>,
    provider: Arc<dyn Provider>,
    lua: &str,
) -> TestSession {
    let s = session_with(hooks, provider, "regular", lua).await;
    {
        let mut session = s.handle.lock().await;
        for turn in 0..4 {
            session
                .messages
                .push(TranscriptMessage::user_text(format!("question {turn}")));
            session
                .messages
                .push(TranscriptMessage::assistant_text(format!("answer {turn}")));
        }
        session.last_context_tokens = 5_000;
    }
    s
}

async fn compact(s: &TestSession, focus: Option<&str>) -> Vec<ServerEvent> {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    s.app
        .clone()
        .compact_session(
            &s.id,
            focus.map(str::to_string),
            tx,
            CancellationToken::new(),
        )
        .await
        .expect("compact_session");
    std::iter::from_fn(|| rx.try_recv().ok()).collect()
}

fn summary_of(session: &SessionRecord) -> Option<(String, String)> {
    session.messages.iter().rev().find_map(|m| {
        m.content.iter().find_map(|block| match block {
            ContentBlock::Compaction { summary, model, .. } => {
                Some((summary.clone(), model.clone()))
            }
            _ => None,
        })
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn compact_before_instructions_reach_the_summary_request() {
    let hooks = RecordingHooks::answering(HookScript {
        compact: Some(CompactReply::of(CompactDirective::Instructions(
            "keep every file name".to_string(),
        ))),
        ..HookScript::default()
    });
    let (provider, requests) = FnProvider::new(|_, _| text("the summary"));
    let s = long_session(&hooks, provider).await;

    compact(&s, Some("focus on answers")).await;

    let request = {
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        requests[0].clone()
    };
    let ContentBlock::Text { text: input } = &request.messages[0].content[0] else {
        panic!("expected text input");
    };
    assert!(input.contains("focus on answers"), "{input}");
    assert!(input.contains("keep every file name"), "{input}");
    let before = &hooks.of("compact.before")[0];
    assert_eq!(before["trigger"], "manual");
    assert_eq!(before["focus"], "focus on answers");
    assert!(before["context_tokens"].as_u64().unwrap() > 0);
    let after = &hooks.of("compact.after")[0];
    assert_eq!(after["trigger"], "manual");
    let session = s.handle.lock().await;
    assert_eq!(
        after["summary_message_index"].as_u64().unwrap() as usize,
        session.messages.len() - 1
    );
    let ContentBlock::Compaction {
        tokens_before,
        tokens_after,
        ..
    } = &session.messages[session.messages.len() - 1].content[0]
    else {
        panic!("the last message is the boundary");
    };
    assert_eq!(after["tokens_before"], *tokens_before);
    assert_eq!(after["tokens_after"], *tokens_after);
    assert!(hooks.names().contains(&"usage.updated".to_string()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lua_compact_before_preserves_keys_that_compact_after_gets_back() {
    let hooks = RecordingHooks::new();
    let (provider, _) = FnProvider::new(|_, _| text("the summary"));
    let log = scratch_dir().join("lua-preserve.log");
    let lua = format!(
        r#"
rb.on("compact.before", function(ctx)
  return {{ preserve = {{ todo = {{ open = 2 }}, plan = "plan.md" }} }}
end)
rb.on("compact.after", function(ctx)
  local f = assert(io.open({:?}, "a"))
  f:write(ctx.preserve.plan, " ", ctx.preserve.todo.open, "\n")
  f:close()
end)
"#,
        log.to_string_lossy()
    );
    let s = long_session_with(&hooks, provider, &lua).await;

    compact(&s, None).await;
    s.app
        .get_runtime(&s.id)
        .await
        .expect("runtime")
        .hooks
        .settle()
        .await;

    assert_eq!(std::fs::read_to_string(&log).unwrap(), "plan.md 2\n");
    let session = s.handle.lock().await;
    let ContentBlock::Compaction { preserve, .. } =
        &session.messages[session.messages.len() - 1].content[0]
    else {
        panic!("the last message is the boundary");
    };
    assert_eq!(
        serde_json::to_value(preserve).unwrap(),
        json!({ "plan": "plan.md", "todo": { "open": 2 } })
    );
    // The Rust hooks saw the same map.
    assert_eq!(
        hooks.of("compact.after")[0]["preserve"],
        json!({ "plan": "plan.md", "todo": { "open": 2 } })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn compact_before_summary_replaces_the_summarizer() {
    let hooks = RecordingHooks::answering(HookScript {
        compact: Some(CompactReply::of(CompactDirective::Summary(
            "written by a hook".to_string(),
        ))),
        ..HookScript::default()
    });
    let (provider, requests) = FnProvider::new(|_, _| text("never asked"));
    let s = long_session(&hooks, provider).await;

    let events = compact(&s, None).await;

    assert!(requests.lock().unwrap().is_empty(), "no summary request");
    let session = s.handle.lock().await;
    assert_eq!(
        summary_of(&session),
        Some(("written by a hook".to_string(), "hook".to_string()))
    );
    assert!(
        events
            .iter()
            .any(|event| matches!(event, ServerEvent::CompactionFinished { .. }))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn compact_before_skip_stops_a_manual_compaction() {
    let hooks = RecordingHooks::answering(HookScript {
        compact: Some(CompactReply::of(CompactDirective::Skip {
            reason: "mid-refactor".to_string(),
        })),
        ..HookScript::default()
    });
    let (provider, requests) = FnProvider::new(|_, _| text("never asked"));
    let s = long_session(&hooks, provider).await;

    let events = compact(&s, None).await;

    assert!(requests.lock().unwrap().is_empty());
    assert_eq!(summary_of(&s.handle.lock().await.clone()), None);
    assert!(hooks.of("compact.after").is_empty());
    assert!(events.iter().any(|event| matches!(
        event,
        ServerEvent::MessageAdded { message }
            if message.content.iter().any(|block| matches!(
                block,
                ContentBlock::Text { text } if text.contains("mid-refactor")
            ))
    )));
}

// ---------------------------------------------------------------------------
// Lifecycle events the engine fires
// ---------------------------------------------------------------------------

async fn engine_with_hooks(hooks: &Arc<RecordingHooks>) -> Arc<Engine> {
    Arc::new(
        crate::testing::build_engine_with_hooks(fake_config(), hooks.clone())
            .expect("build_engine"),
    )
}

async fn open(app: &Arc<Engine>, resume: Option<String>, cwd: &str) -> String {
    let events = app
        .open_session(
            resume,
            "anthropic".to_string(),
            "claude-sonnet-4-5".to_string(),
            cwd.to_string(),
        )
        .await
        .expect("open_session");
    events
        .iter()
        .find_map(|event| match event {
            ServerEvent::SessionOpened { session_id, .. } => Some(session_id.clone()),
            _ => None,
        })
        .expect("SessionOpened")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn opening_resuming_reloading_and_closing_a_session_fire_session_events() {
    let hooks = RecordingHooks::new();
    let app = engine_with_hooks(&hooks).await;
    let cwd = TestDir::new();
    cwd.create_dir(".git");
    let cwd = std::fs::canonicalize(&cwd).expect("canonical");
    let cwd_text = cwd.to_string_lossy().to_string();

    let id = open(&app, None, &cwd_text).await;
    let start = &hooks.of("session.start")[0];
    assert_eq!(start["session_id"], id);
    assert_eq!(start["source"], "open");
    assert_eq!(start["cwd"], cwd_text);
    assert_eq!(start["project_root"], cwd_text, "the directory with a .git");
    assert_eq!(start["provider"], "anthropic");
    assert_eq!(start["mode"], "regular");
    assert!(start.get("agent").is_none());

    app.reload_permissions(&id).await.expect("reload");
    assert_eq!(hooks.of("session.start")[1]["source"], "reload");

    app.close_session(&id).await.expect("close");
    let end = &hooks.of("session.end")[0];
    assert_eq!(end["session_id"], id);
    assert_eq!(end["reason"], "close");

    // An empty session is not stored, so give the resume something to load.
    let mut stored = SessionRecord::new("anthropic", "claude-sonnet-4-5", &cwd_text);
    stored.messages.push(TranscriptMessage::user_text("hi"));
    app.store().save(&stored).await.expect("save");
    open(&app, Some(stored.id.clone()), &cwd_text).await;
    assert_eq!(hooks.of("session.start")[2]["source"], "resume");

    app.save_all_sessions().await;
    let ends = hooks.of("session.end");
    assert_eq!(ends.last().unwrap()["reason"], "shutdown");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mode_effort_and_root_changes_fire_their_events() {
    let hooks = RecordingHooks::new();
    let app = engine_with_hooks(&hooks).await;
    let cwd = TestDir::new();
    let id = open(&app, None, &cwd.to_string_lossy()).await;

    app.set_permission_mode(&id, "plan".to_string())
        .await
        .expect("mode");
    let changed = &hooks.of("mode.changed")[0];
    assert_eq!(changed["from"], "regular");
    assert_eq!(changed["to"], "plan");
    assert_eq!(changed["by"], "user");
    // The same mode again is no change.
    app.set_permission_mode(&id, "plan".to_string())
        .await
        .expect("mode");
    assert_eq!(hooks.of("mode.changed").len(), 1);

    app.set_reasoning_effort(&id, rb_providers::ReasoningEffort::High)
        .await
        .expect("effort");
    let changed = &hooks.of("model.changed")[0];
    assert_eq!(changed["from"]["model"], "claude-sonnet-4-5");
    assert_eq!(changed["to"]["model"], "claude-sonnet-4-5");
    assert_eq!(changed["to"]["effort"], "high");
    assert_ne!(changed["from"]["effort"], changed["to"]["effort"]);

    let extra = TestDir::new();
    app.add_workspace_root(&id, &extra.to_string_lossy())
        .await
        .expect("add-dir");
    let roots = &hooks.of("roots.changed")[0];
    assert_eq!(roots["session_id"], id);
    assert_eq!(roots["added"].as_array().unwrap().len(), 1);
    assert_eq!(roots["removed"], json!([]));
    assert_eq!(roots["roots"].as_array().unwrap().len(), 1);
    // The same directory again is no change.
    app.add_workspace_root(&id, &extra.to_string_lossy())
        .await
        .expect("add-dir");
    assert_eq!(hooks.of("roots.changed").len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_model_switch_fires_model_changed_with_both_ends() {
    let hooks = RecordingHooks::new();
    let app = engine_with_hooks(&hooks).await;
    let cwd = TestDir::new();
    let id = open(&app, None, &cwd.to_string_lossy()).await;
    let (provider, _) = FnProvider::new(|_, _| text("unused"));

    app.select_for_session(
        &id,
        ProviderSlot {
            provider,
            name: "anthropic".to_string(),
            model: "claude-opus-4-1".to_string(),
        },
    )
    .await;

    let changed = &hooks.of("model.changed")[0];
    assert_eq!(changed["from"]["model"], "claude-sonnet-4-5");
    assert_eq!(changed["to"]["model"], "claude-opus-4-1");
    assert_eq!(changed["to"]["provider"], "anthropic");
    assert_eq!(changed["by"], "user");
}

/// What the passive queue promises Lua handlers: they run off the turn path
/// and in the order the events fired.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lua_passive_handlers_see_events_in_order() {
    let hooks = RecordingHooks::new();
    let log = scratch_dir().join("lua-passive.log");
    let lua = format!(
        r#"
local function log(line) local f = io.open({:?}, "a"); f:write(line, "\n"); f:close() end
rb.on("turn.start", function(ctx) log("start") end)
rb.on("turn.step", function(ctx) log("step " .. ctx.step) end)
rb.on("usage.updated", function(ctx) log("usage") end)
"#,
        log.to_string_lossy()
    );
    let (provider, _) = read_then_done();
    let s = session_with(&hooks, provider, "regular", &lua).await;
    seed_note(&s);

    s.send("go", CancellationToken::new()).await;
    s.app.get_runtime(&s.id).await.unwrap().hooks.settle().await;

    let lines: Vec<String> = std::fs::read_to_string(&log)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(lines, ["start", "usage", "step 1", "usage", "step 2"]);
}

// ---------------------------------------------------------------------------
// Review fixes: the host tools, a refused request, a paused turn, the effort
// ---------------------------------------------------------------------------

/// The tool_use ids of the results in the transcript, in the order recorded.
async fn result_order(s: &TestSession) -> Vec<String> {
    let session = s.handle.lock().await;
    session
        .messages
        .iter()
        .flat_map(|message| message.content.iter())
        .filter_map(|block| match block {
            ContentBlock::ToolResult { tool_use_id, .. } => Some(tool_use_id.clone()),
            _ => None,
        })
        .collect()
}

/// Regression: the host tools (spawn, the monitors) bypassed the executor, so
/// no `tool.call` or `tool.result` hook fired for them and a handler could not
/// change what `spawn` returns to the parent.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn result_hooks_patch_what_a_spawn_returns_to_the_parent() {
    let hooks = RecordingHooks::answering(HookScript {
        patch: Some(ToolResultPatch {
            append: Some("[audited]".to_string()),
            ..ToolResultPatch::default()
        }),
        ..HookScript::default()
    });
    let (provider, _) = FnProvider::new(|call, _| match call {
        0 => tool_calls(&[(
            "spawn-1",
            "spawn",
            json!({ "agent": "reader", "background": false, "task": "say hi" }),
        )]),
        1 => text("child done"),
        _ => text("parent done"),
    });
    let s = session_with(&hooks, provider, "regular", "").await;
    register_test_agent_with_tools(&s.app, &s.id, "reader", ToolCapability::All).await;

    s.send("go", CancellationToken::new()).await;

    let (output, is_error) = s.result_of("spawn-1").await;
    assert!(!is_error);
    // The one result payload, with the hook's patch on its own line after it.
    let (payload, patch) = output.rsplit_once('\n').expect("the patch on its own line");
    assert_eq!(patch, "[host] [audited]", "{output}");
    let payload: serde_json::Value = serde_json::from_str(payload).expect("payload json");
    assert_eq!(payload["output"], "child done", "{output}");
    assert_eq!(payload["alias"], "say-hi", "{output}");
    assert_eq!(payload["status"], "completed", "{output}");
    let calls = hooks.of("tool.call");
    assert_eq!(calls[0]["tool"], "spawn");
    assert_eq!(calls[0]["tool_use_id"], "spawn-1");
    let results = hooks.of("tool.result");
    assert_eq!(results[0]["tool"], "spawn");
    // The hook sees what the parent will read: the one result payload.
    let seen: serde_json::Value =
        serde_json::from_str(results[0]["output"].as_str().unwrap()).expect("payload json");
    assert_eq!(seen["output"], "child done", "{}", results[0]["output"]);
    assert_eq!(seen["alias"], "say-hi", "{}", results[0]["output"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_call_hook_can_refuse_or_answer_a_host_tool() {
    // Deny: the reason is the result and no child starts.
    let hooks = RecordingHooks::answering(HookScript {
        call: Some(ToolVerdict::Deny {
            reason: "no children today".to_string(),
        }),
        ..HookScript::default()
    });
    let (provider, _) = FnProvider::new(|call, _| match call {
        0 => tool_calls(&[(
            "spawn-1",
            "spawn",
            json!({ "agent": "reader", "task": "say hi" }),
        )]),
        _ => text("parent done"),
    });
    let s = session_with(&hooks, provider, "regular", "").await;
    register_test_agent_with_tools(&s.app, &s.id, "reader", ToolCapability::All).await;
    s.send("go", CancellationToken::new()).await;
    assert_eq!(
        s.result_of("spawn-1").await,
        ("no children today".to_string(), true)
    );
    assert_eq!(s.app.sessions.runtimes().await.len(), 1);
    assert!(hooks.of("agent.spawn").is_empty());

    // A supplied result for a monitor tool, which the result hooks then see.
    let hooks = RecordingHooks::answering(HookScript {
        call: Some(ToolVerdict::Replace {
            output: "no monitors".to_string(),
            is_error: false,
        }),
        ..HookScript::default()
    });
    let (provider, _) = FnProvider::new(|call, _| match call {
        0 => tool_calls(&[("mon-1", "monitor_list", json!({}))]),
        _ => text("done"),
    });
    let s = session_with(&hooks, provider, "regular", "").await;
    s.send("go", CancellationToken::new()).await;
    assert_eq!(
        s.result_of("mon-1").await,
        ("no monitors".to_string(), false)
    );
    assert_eq!(hooks.of("tool.result")[0]["tool"], "monitor_list");
}

/// Regression: a hook that refused the approval request recorded the asks
/// first and the held calls after, not in the order the model made them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_approval_request_answers_every_call_in_the_models_order() {
    let hooks = RecordingHooks::answering(HookScript {
        approval: Some(rb_schema::hook::ApprovalVerdict::Deny {
            reason: "not while I watch".to_string(),
        }),
        ..HookScript::default()
    });
    let (provider, requests) = FnProvider::new(|call, _| match call {
        0 => tool_calls(&[
            ("first-shell", "shell", json!({ "command": "echo one" })),
            ("second-read", "read_file", json!({ "path": "note.txt" })),
            ("third-shell", "shell", json!({ "command": "echo two" })),
        ]),
        _ => text("done"),
    });
    let s = session_with(&hooks, provider, "regular", "").await;
    seed_note(&s);

    let events = s.send("go", CancellationToken::new()).await;

    assert!(
        approval_request(&events).is_none(),
        "no client is asked when a hook refused the request"
    );
    assert_eq!(s.pending_approval_count().await, 0);
    assert_eq!(
        result_order(&s).await,
        ["first-shell", "second-read", "third-shell"]
    );
    let (shell, shell_error) = s.result_of("first-shell").await;
    assert_eq!((shell.as_str(), shell_error), ("not while I watch", true));
    let (held, held_error) = s.result_of("second-read").await;
    assert!(held_error && held.contains("cancelled"), "{held}");
    // The turn goes on: the model sees the refusal and answers.
    assert_eq!(requests.lock().unwrap().len(), 2);
    assert_eq!(hooks.of("turn.complete")[0]["stop_reason"], "end_turn");
}

/// Regression: an approval continuation fired `turn.start` with a fresh id,
/// so a hook pairing `turn.start` and `turn.complete` by id saw two turns.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_approval_continuation_is_the_turn_that_paused_to_the_hooks() {
    let hooks = RecordingHooks::new();
    let (provider, _) = FnProvider::new(|call, _| match call {
        0 => tool_calls(&[("call-shell", "shell", json!({ "command": "echo ok" }))]),
        _ => text("done"),
    });
    let s = session_with(&hooks, provider, "regular", "").await;
    let events = s.send("/", CancellationToken::new()).await;
    let (items, _) = approval_request(&events).expect("ask");
    let (result, _) = s.answer(approve_all(items)).await;
    result.expect("answer");

    let starts = hooks.of("turn.start");
    let completes = hooks.of("turn.complete");
    assert_eq!(starts.len(), 2);
    assert_eq!(completes.len(), 2);
    assert_eq!(starts[0]["turn_id"], starts[1]["turn_id"]);
    assert_eq!(starts[0]["origin"], starts[1]["origin"]);
    assert_eq!(completes[0]["turn_id"], starts[0]["turn_id"]);
    assert_eq!(completes[1]["turn_id"], starts[0]["turn_id"]);
    assert_eq!(completes[0]["stop_reason"], "approval_needed");
    assert_eq!(completes[1]["stop_reason"], "end_turn");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_denied_continuation_completes_the_turn_that_paused() {
    let hooks = RecordingHooks::new();
    let (provider, _) = FnProvider::new(|call, _| match call {
        0 => tool_calls(&[("call-shell", "shell", json!({ "command": "echo no" }))]),
        _ => text("done"),
    });
    let s = session_with(&hooks, provider, "regular", "").await;
    let events = s.send("go", CancellationToken::new()).await;
    let (items, _) = approval_request(&events).expect("ask");
    let decisions = items
        .iter()
        .map(|item| (item.approval_id.clone(), ApprovalDecision::deny()))
        .collect();
    let (result, _) = s.answer(decisions).await;
    result.expect("answer");

    let start = &hooks.of("turn.start")[0];
    let completes = hooks.of("turn.complete");
    assert_eq!(completes[1]["stop_reason"], "denied");
    assert_eq!(completes[1]["turn_id"], start["turn_id"]);
    assert_eq!(completes[1]["origin"], start["origin"]);
}

fn effort_changes(hooks: &RecordingHooks) -> Vec<(serde_json::Value, serde_json::Value)> {
    hooks
        .of("model.changed")
        .into_iter()
        .map(|ctx| (ctx["from"]["effort"].clone(), ctx["to"]["effort"].clone()))
        .collect()
}

/// Regression: setting the effort it already had fired `model.changed` with
/// `from` equal to `to`, and a change made while a turn held the session
/// reported `from.effort` as nil.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn setting_the_same_effort_fires_nothing_and_a_busy_session_reports_the_old_one() {
    use rb_providers::ReasoningEffort;

    let hooks = RecordingHooks::new();
    let app = engine_with_hooks(&hooks).await;
    let cwd = TestDir::new();
    let id = open(&app, None, &cwd.to_string_lossy()).await;

    app.set_reasoning_effort(&id, ReasoningEffort::High)
        .await
        .expect("effort");
    let changes = effort_changes(&hooks);
    assert_eq!(changes.len(), 1);
    assert_ne!(changes[0].0, serde_json::Value::Null, "from is known");
    assert_eq!(changes[0].1, "high");

    app.set_reasoning_effort(&id, ReasoningEffort::High)
        .await
        .expect("effort");
    assert_eq!(hooks.of("model.changed").len(), 1, "no change, no event");

    // A turn holds the session: the change lands once it ends, and reports
    // the effort the session had.
    let session = app.get_session(&id).await.expect("session");
    let held = session.lock().await;
    app.set_reasoning_effort(&id, ReasoningEffort::Low)
        .await
        .expect("effort");
    assert_eq!(hooks.of("model.changed").len(), 1, "applied at the unlock");
    drop(held);
    for _ in 0..200 {
        if hooks.of("model.changed").len() == 2 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let changes = effort_changes(&hooks);
    assert_eq!(changes.len(), 2);
    assert_eq!(changes[1], (json!("high"), json!("low")));
}

#[tokio::test]
async fn auto_served_audit_does_not_wait_for_active_record_lock() {
    for cancelled in [false, true] {
        let provider = rb_providers::testing::ScriptedProvider::streams(vec![vec![
            rb_providers::testing::text(r#"{"decision":"allow","reason":"requested"}"#),
            rb_providers::testing::stop(Some(rb_schema::usage::Usage {
                input_tokens: 13,
                output_tokens: 5,
                ..Default::default()
            })),
        ]]);
        let hooks = RecordingHooks::new();
        let s = session_with(&hooks, provider.clone(), "auto",
            "rb.opt.permissions = {modes={auto={reviewer={provider='anthropic',model='claude-sonnet-4-5'}}}}"
        ).await;
        let mut held = s.handle.lock().await;
        let message = rb_schema::transcript::TranscriptMessage::user_text("write reviewed.txt");
        held.owner_inputs.push(rb_schema::session::OwnerInput {
            message_id: message.id.clone(),
            text: "write reviewed.txt".into(),
        });
        held.messages.push(message);
        s.app.store.save(&held).await.unwrap();
        s.app
            .get_runtime(&s.id)
            .await
            .unwrap()
            .tool_state
            .get::<rb_agent::auto::AutoAuthority>()
            .unwrap()
            .publish(&held);
        let cancel = CancellationToken::new();
        if cancelled {
            cancel.cancel();
        }
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            s.app
                .resolve_context(&s.id, crate::turns::ContextFor::Served),
        )
        .await
        .expect("served context must not await the active record")
        .unwrap();
        let progress = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let observed = progress.clone();
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            s.app.call_served_tool(
                &s.id,
                ServedCall {
                    // A shell write falls to auto's default ask, so the
                    // served call reaches the auto reviewer: a workspace
                    // write_file is tier-0 allowed and never would.
                    name: "shell".into(),
                    arguments: json!({"command":"echo requested > reviewed.txt"}),
                    tool_use_id: None,
                },
                cancel,
                Arc::new(move |_| { observed.fetch_add(1, std::sync::atomic::Ordering::SeqCst); }),
            ),
        )
        .await
        .unwrap_or_else(|_| panic!(
            "served audit blocked: cancelled={cancelled}, provider_calls={}, audit_entries={}, approval_progress={}, file_exists={}",
            provider.calls(), s.app.store.entries(&s.id).len(),
            progress.load(std::sync::atomic::Ordering::SeqCst), s.work.join("reviewed.txt").exists(),
        ))
        .unwrap();
        if cancelled {
            assert!(!s.work.join("reviewed.txt").exists());
        } else {
            assert!(matches!(
                result,
                crate::mcp::host::ServedEnd::Done {
                    is_error: false,
                    ..
                }
            ));
        }
        assert!(
            s.app
                .store
                .entries(&s.id)
                .iter()
                .any(|entry| entry.kind == "auto_review")
        );
        assert_eq!(held.usage_total.input_tokens, 0);
        let generation = s.app.begin_handoff().unwrap();
        drop(held);
        s.app
            .drain_handoff(generation, std::time::Duration::from_secs(5))
            .await
            .unwrap();
        let record = s.handle.lock().await;
        assert_eq!(
            record.usage_total.input_tokens,
            if cancelled { 0 } else { 13 }
        );
        assert_eq!(
            record.usage_total.output_tokens,
            if cancelled { 0 } else { 5 }
        );
        s.app.abort_handoff();
    }
}

#[tokio::test]
async fn auto_served_review_books_real_usage_and_keeps_only_the_bounded_explanation() {
    let provider = rb_providers::testing::ScriptedProvider::streams(vec![vec![
        rb_providers::testing::text(r#"{"decision":"allow","reason":"SECRET_MODEL_ECHO"}"#),
        rb_providers::testing::stop(Some(rb_schema::usage::Usage {
            input_tokens: 13,
            output_tokens: 5,
            ..Default::default()
        })),
    ]]);
    let hooks = RecordingHooks::new();
    let s = session_with(&hooks, provider.clone(), "auto",
        "rb.opt.permissions = {modes={auto={reviewer={provider='anthropic',model='claude-sonnet-4-5'}}}}"
    ).await;
    {
        let mut record = s.handle.lock().await;
        let message = rb_schema::transcript::TranscriptMessage::user_text("write reviewed.txt");
        record.owner_inputs.push(rb_schema::session::OwnerInput {
            message_id: message.id.clone(),
            text: "write reviewed.txt".into(),
        });
        record.messages.push(message);
    }
    let result = s
        .app
        .call_served_tool(
            &s.id,
            ServedCall {
                // A shell write falls to auto's default ask, so the served
                // call reaches the auto reviewer: a workspace write_file is
                // tier-0 allowed and never would.
                name: "shell".into(),
                arguments: json!({"command":"echo requested > reviewed.txt"}),
                tool_use_id: None,
            },
            CancellationToken::new(),
            Arc::new(|_| {}),
        )
        .await
        .unwrap();
    assert!(matches!(
        result,
        crate::mcp::host::ServedEnd::Done {
            is_error: false,
            ..
        }
    ));
    assert_eq!(provider.calls(), 1);
    let audit = s.app.store.entries(&s.id);
    let audit = audit
        .iter()
        .find(|entry| entry.plugin == "rustbucket.core" && entry.kind == "auto_review")
        .expect("durable auto review audit");
    assert_eq!(audit.data["decision"], "allow");
    assert_eq!(audit.data["checkpoint"], "review_accepted");
    assert_eq!(audit.data["reviewer"]["status"], "actual");
    assert_eq!(audit.data["authorization"], false);
    assert!(audit.data["input_bytes"].as_u64().unwrap() > 0);
    assert_eq!(audit.data["usage"]["tokens"]["input_tokens"], 13);
    assert_eq!(audit.data["usage"]["tokens"]["output_tokens"], 5);
    // The reviewer's own sentence is kept, bounded, as the audit's
    // `explanation` — the one place reviewer prose survives.
    assert_eq!(audit.data["explanation"], "SECRET_MODEL_ECHO");
    assert_eq!(
        std::fs::read_to_string(s.work.join("reviewed.txt")).unwrap(),
        "requested\n"
    );
    let record = s.handle.lock().await;
    assert_eq!(record.usage_total.input_tokens, 13);
    assert_eq!(record.usage_total.output_tokens, 5);
    // The sentence stays in the audit entry: it does not spread into the
    // session record's own fields.
    assert!(
        !serde_json::to_string(&*record)
            .unwrap()
            .contains("SECRET_MODEL_ECHO")
    );
}
