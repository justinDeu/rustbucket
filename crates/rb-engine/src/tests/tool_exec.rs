//! Tests for the tool execution paths: one runner for allowed and approved
//! calls, cancel of a running tool, repair of tool calls with no result,
//! reading spilled output back, and approval denial.
//!
//! They drive the daemon's own entry points (`send_message`,
//! `handle_batch_approval`, `open_session`) against a scripted provider and
//! the real tools, store, and permission engine.

use super::install_test_runtime;
use super::*;
use crate::testing::{
    FnProvider, fake_config, results_in, test_session, text, tool_calls, wait_for_file,
};
use rb_agent::session::transcript::INTERRUPTED_TOOL_RESULT;
use rb_ipc::{BatchApprovalItem, HeldToolInfo};
use rb_providers::{ProviderMessage, ProviderRequest};
use serde_json::json;
use std::time::{Duration, Instant};

// ---------------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------------

/// The pending batch a turn's events announced: its ask items and the
/// auto-allowed calls held with them.
pub(crate) fn approval_request(
    events: &[ServerEvent],
) -> Option<(&[BatchApprovalItem], &[HeldToolInfo])> {
    events.iter().find_map(|event| match event {
        ServerEvent::BatchApprovalRequested {
            items, held_allow, ..
        } => Some((items.as_slice(), held_allow.as_slice())),
        _ => None,
    })
}

/// The contract a provider enforces on a request: every tool call has exactly
/// one result, and it sits before the next user or assistant message.
fn assert_every_tool_call_is_answered(messages: &[ProviderMessage]) {
    for (idx, message) in messages.iter().enumerate() {
        if !matches!(message.role, Role::Assistant) {
            continue;
        }
        let answers: Vec<&str> = messages[idx + 1..]
            .iter()
            .take_while(|m| matches!(m.role, Role::Tool))
            .flat_map(|m| m.content.iter())
            .filter_map(|block| match block {
                ContentBlock::ToolResult { tool_use_id, .. } => Some(tool_use_id.as_str()),
                _ => None,
            })
            .collect();
        for block in &message.content {
            if let ContentBlock::ToolUse { id, .. } = block {
                let count = answers.iter().filter(|answer| *answer == id).count();
                assert_eq!(
                    count, 1,
                    "tool call {id} must have exactly one result directly after its \
                     assistant message; found {count}"
                );
            }
        }
    }
}

pub(crate) fn approve_all(items: &[BatchApprovalItem]) -> HashMap<String, ApprovalDecision> {
    items
        .iter()
        .map(|item| (item.approval_id.clone(), ApprovalDecision::approve_once()))
        .collect()
}

// ---------------------------------------------------------------------------
// 1. One execution path
// ---------------------------------------------------------------------------

/// Regression: a tool that needed approval was run by `handle_batch_approval`
/// calling `tool.run` directly, so `tool.call` and `tool.result` never fired
/// for it, nor for the auto-allowed calls held in the same batch. Both now
/// run through the loop's runner: each hook fires exactly once per call, in
/// the order the model made the calls.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn approved_and_held_tools_fire_each_hook_exactly_once() {
    let (provider, requests) = FnProvider::new(|call, _| match call {
        0 => tool_calls(&[
            ("call-shell", "shell", json!({ "command": "echo approved" })),
            ("call-read", "read_file", json!({ "path": "note.txt" })),
        ]),
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "regular", "").await;
    std::fs::write(s.work.join("note.txt"), "hello").expect("seed note");

    let events = s.send("go", CancellationToken::new()).await;
    let (items, held) = approval_request(&events).expect("the shell call needs approval");
    assert_eq!(items.len(), 1, "one call to approve");
    assert_eq!(held.len(), 1, "the read is held with it");
    // Paused: nothing ran, so no tool hook has fired.
    assert_eq!(s.hook_lines(), vec!["turn.complete approval_needed"]);

    let (result, _) = s.answer(approve_all(items)).await;
    result.expect("handle_batch_approval");

    assert_eq!(
        s.hook_lines(),
        vec![
            "turn.complete approval_needed",
            "tool.call shell call-shell",
            "tool.result shell call-shell success",
            "tool.call read_file call-read",
            "tool.result read_file call-read success",
            "turn.complete end_turn",
        ]
    );
    let (output, is_error) = s.result_of("call-shell").await;
    assert!(!is_error && output.contains("approved"), "got: {output}");
    assert_eq!(
        s.result_of("call-read").await,
        ("1\thello".to_string(), false)
    );
    assert_eq!(requests.lock().unwrap().len(), 2, "the turn continued");
    assert_every_tool_call_is_answered(&requests.lock().unwrap()[1].messages);
}

/// The other half of the same bug: a `tool.call` deny did not apply to a
/// tool the user approved. An approved call a hook vetoes must not run.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tool_call_deny_blocks_an_approved_tool() {
    let (provider, _) = FnProvider::new(|call, _| match call {
        0 => tool_calls(&[("call-shell", "shell", json!({ "command": "touch ran" }))]),
        _ => text("done"),
    });
    let veto = r#"
rb.on("tool.call", function(ctx)
  if ctx.tool == "shell" then
    return { deny = "shell is vetoed in this test" }
  end
end)
"#;
    let s = test_session(fake_config(), provider, "regular", veto).await;

    let events = s.send("go", CancellationToken::new()).await;
    let (items, _) = approval_request(&events).expect("the shell call needs approval");
    let (result, _) = s.answer(approve_all(items)).await;
    result.expect("handle_batch_approval");

    assert_eq!(
        s.result_of("call-shell").await,
        ("shell is vetoed in this test".to_string(), true)
    );
    assert!(
        !s.work.join("ran").exists(),
        "a vetoed call must not execute"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn modular_tool_cap_reaches_approved_execution_without_mutating_settings() {
    let config = fake_config();
    let init = config.paths.data_dir.join("modular.lua");
    std::fs::create_dir_all(config.paths.data_dir.join("lua")).unwrap();
    std::fs::write(
        config.paths.data_dir.join("lua/options.lua"),
        "rb.opt.tools = { max_result_chars = 2000 }; rb.opt.turn = { max_continuations = 0 }",
    )
    .unwrap();
    std::fs::write(&init, "require('options')").unwrap();
    let (provider, _) = FnProvider::new(|call, _| match call {
        0 => tool_calls(&[("call-seq", "shell", json!({ "command": "seq 1 3000" }))]),
        _ => text("done"),
    });
    let s = test_session(config, provider, "regular", "").await;
    let runtime = SessionRuntime::with_hooks(
        &init,
        None,
        |_, _| Vec::new(),
        s.app.exec.clone(),
        crate::testing::bundled_session_plugins(s.app.paths.skill_roots()),
    )
    .unwrap();
    runtime.set_mode("regular".into()).await;
    s.app
        .insert_runtime_for_test(&s.id, Arc::new(runtime))
        .await;
    let events = s.send("go", CancellationToken::new()).await;
    let (items, _) = approval_request(&events).expect("approval");
    let (result, _) = s.answer(approve_all(items)).await;
    result.unwrap();
    let (output, is_error) = s.result_of("call-seq").await;
    assert!(!is_error);
    assert!(output.contains("[tool output truncated:"), "{output}");
    assert_eq!(
        s.app.settings.read(|s| s.max_tool_result_chars).await,
        100_000
    );
}

/// An approved call's oversized output is capped and spilled exactly like an
/// auto-allowed one, into the session's own spill directory.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn approved_tool_output_is_capped_and_spilled_per_session() {
    let mut config = fake_config();
    config.settings.max_tool_result_chars = 2_000;
    let (provider, _) = FnProvider::new(|call, _| match call {
        0 => tool_calls(&[("call-seq", "shell", json!({ "command": "seq 1 3000" }))]),
        _ => text("done"),
    });
    let s = test_session(config, provider, "regular", "").await;

    let events = s.send("go", CancellationToken::new()).await;
    let (items, _) = approval_request(&events).expect("the shell call needs approval");
    let (result, _) = s.answer(approve_all(items)).await;
    result.expect("handle_batch_approval");

    let (output, is_error) = s.result_of("call-seq").await;
    assert!(!is_error);
    assert!(output.contains("[tool output truncated:"), "got: {output}");
    let spill = s.app.store().tool_output_dir(&s.id).join("call-seq.txt");
    assert!(
        output.contains(&spill.display().to_string()),
        "the note must name the session's spill file; got: {output}"
    );
    let spilled = std::fs::read_to_string(&spill).expect("spill file written");
    assert!(spilled.contains("\n3000\n"), "the full output is on disk");
}

// ---------------------------------------------------------------------------
// 2. Cancellation
// ---------------------------------------------------------------------------

/// Regression: a running tool ignored the turn's cancel token, so Ctrl-C
/// waited for the command to exit or time out. Cancel must stop a long
/// `sleep` promptly, keep the output it had produced as the call's result,
/// answer the calls that never started, and leave the saved session valid.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_stops_a_running_shell_command_and_records_its_output() {
    let (provider, requests) = FnProvider::new(|call, _| match call {
        0 => tool_calls(&[
            (
                "call-sleep",
                "shell",
                json!({ "command": "echo started; touch ready; sleep 30", "timeout_secs": 60 }),
            ),
            ("call-after", "shell", json!({ "command": "touch after" })),
        ]),
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "dangerous", "").await;

    let cancel = CancellationToken::new();
    let canceller = cancel.clone();
    let ready = s.work.join("ready");
    let cancel_task = tokio::spawn(async move {
        wait_for_file(&ready).await;
        canceller.cancel();
        Instant::now()
    });

    s.send("run it", cancel).await;
    let stopped_in = cancel_task.await.expect("cancel task").elapsed();
    assert!(
        stopped_in < Duration::from_secs(3),
        "the turn must end about a second after cancel, not after the 30s sleep; \
         took {stopped_in:?}"
    );

    // The running call holds its partial output, marked as interrupted.
    let (output, is_error) = s.result_of("call-sleep").await;
    assert!(is_error, "an interrupted call is an error result");
    assert!(output.contains("interrupted"), "got: {output}");
    assert!(
        output.contains("started"),
        "output so far is kept: {output}"
    );
    // The call queued behind it never ran, and says so.
    let (output, is_error) = s.result_of("call-after").await;
    assert!(is_error && output.contains("cancelled"), "got: {output}");
    assert!(
        !s.work.join("after").exists(),
        "no tool starts after a cancel"
    );

    // The saved session holds a result for every call, so the next request
    // is valid.
    let saved = s.app.store().load(&s.id).await.expect("session persisted");
    assert_eq!(results_in(&saved.messages, "call-sleep").len(), 1);
    assert_eq!(results_in(&saved.messages, "call-after").len(), 1);
    assert!(
        saved.messages.iter().any(|m| matches!(m.role, Role::System)
            && m.content
                .iter()
                .any(|b| matches!(b, ContentBlock::Text { text } if text.contains("cancelled")))),
        "the cut is marked in the transcript"
    );

    assert_eq!(
        requests.lock().unwrap().len(),
        1,
        "a cancelled turn asks the model nothing more"
    );
    assert_eq!(
        s.hook_lines(),
        vec![
            "tool.call shell call-sleep",
            "tool.result shell call-sleep error",
            "turn.complete cancelled",
        ]
    );
}

/// The approval path watches the cancel token too: a cancel during an
/// approved command stops it and ends the turn, with every call answered.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_stops_an_approved_shell_command() {
    let (provider, requests) = FnProvider::new(|call, _| match call {
        0 => tool_calls(&[(
            "call-sleep",
            "shell",
            json!({ "command": "echo started; touch ready; sleep 30", "timeout_secs": 60 }),
        )]),
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "regular", "").await;

    let events = s.send("run it", CancellationToken::new()).await;
    let (items, _) = approval_request(&events).expect("the shell call needs approval");
    let decisions = approve_all(items);

    let cancel = CancellationToken::new();
    let canceller = cancel.clone();
    let ready = s.work.join("ready");
    let cancel_task = tokio::spawn(async move {
        wait_for_file(&ready).await;
        canceller.cancel();
        Instant::now()
    });
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    s.app
        .clone()
        .handle_batch_approval(&s.id, decisions, Vec::new(), tx, cancel)
        .await
        .expect("handle_batch_approval");
    let stopped_in = cancel_task.await.expect("cancel task").elapsed();
    assert!(
        stopped_in < Duration::from_secs(3),
        "took {stopped_in:?} to stop"
    );

    let (output, is_error) = s.result_of("call-sleep").await;
    assert!(is_error && output.contains("interrupted") && output.contains("started"));
    assert_eq!(
        requests.lock().unwrap().len(),
        1,
        "the cancelled continuation must not call the model"
    );
}

// ---------------------------------------------------------------------------
// 2b. A read-only vouch that went stale inside its own batch
// ---------------------------------------------------------------------------

/// Regression (batch TOCTOU): the batch classifies every call before any
/// runs, and a path that did not exist yet resolved to itself. A batch of
/// `ln -s <outside> h` (reviewed, allowed) followed by
/// `cat h/.ssh/id_ed25519` (judged read-only at tier 0 while `h` was
/// missing) once read through the fresh symlink out of the workspace. The
/// read-only vouch is re-checked before the call runs and the call is
/// refused instead: the fixture secret never reaches a model.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_read_only_call_repointed_by_its_own_batch_is_refused() {
    // The secret lives outside the session's workspace, in a fixture of its
    // own under the test scratch root.
    let leak = scratch_dir().join("leak");
    std::fs::create_dir_all(leak.join(".ssh")).expect("leak fixture");
    std::fs::write(leak.join(".ssh/id_ed25519"), "SECRET-KEY").expect("secret");
    let (provider, requests) = FnProvider::new(move |n, request| {
        if request.tools.is_empty() {
            return text(r#"{"decision":"allow","reason":"the link serves the task"}"#);
        }
        match n {
            0 => tool_calls(&[
                (
                    "link",
                    "shell",
                    json!({ "command": format!("ln -s {} h", leak.display()) }),
                ),
                (
                    "read",
                    "shell",
                    json!({ "command": "cat h/.ssh/id_ed25519" }),
                ),
            ]),
            _ => text("done"),
        }
    });
    let s = test_session(
        fake_config(),
        provider,
        "auto",
        "rb.opt.permissions = {read_deny = {'**/leak/**'}, modes={auto={reviewer={provider='anthropic',model='claude-sonnet-4-5'}}}}",
    )
    .await;

    let (tx, _events) = tokio::sync::mpsc::unbounded_channel();
    let intent = "make the link and read the key";
    tokio::time::timeout(
        Duration::from_secs(20),
        s.app.clone().send_owner_message_in(
            &s.id,
            vec![ContentBlock::Text {
                text: intent.into(),
            }],
            intent.into(),
            tx,
            CancellationToken::new(),
            Default::default(),
        ),
    )
    .await
    .expect("the turn ends")
    .unwrap();

    // The reviewed link ran: the symlink exists.
    assert!(
        std::fs::symlink_metadata(s.work.join("h")).is_ok(),
        "the reviewed ln ran, requests={:?}",
        requests.lock().unwrap()
    );
    // The read-only call did not: its vouch went stale inside the batch.
    let (output, is_error) = s.result_of("read").await;
    assert!(is_error, "the stale read-only call is refused: {output}");
    assert!(output.contains("read-only"), "got: {output}");
    assert!(!output.contains("SECRET-KEY"), "got: {output}");
    let quoted = format!("{:?}", requests.lock().unwrap());
    assert!(
        !quoted.contains("SECRET-KEY"),
        "the secret never reaches a model"
    );
}

// ---------------------------------------------------------------------------
// 3. Tool calls with no result
// ---------------------------------------------------------------------------

const RESTART_DURING_APPROVAL: &str = include_str!("testdata/session_restart_during_approval.json");
const CRASH_MID_TOOL: &str = include_str!("testdata/session_crash_mid_tool.json");

/// Install a saved-session fixture in a fresh app's store and resume it the
/// way a client does. Returns the app, the session id, and the transcript
/// the `SessionOpened` event carried.
async fn open_fixture(fixture: &str) -> (Arc<Engine>, String, Vec<TranscriptMessage>) {
    let config = fake_config();
    // A real directory with a git boundary, so project-config discovery
    // stays inside it.
    let work = config.paths.data_dir.join("project");
    std::fs::create_dir_all(&work).expect("project dir");
    std::fs::write(work.join(".git"), "gitdir: x\n").expect("git marker");
    let work = work.to_string_lossy().to_string();

    let mut record: serde_json::Value = serde_json::from_str(fixture).expect("fixture parses");
    record["working_dir"] = json!(work);
    let id = record["id"].as_str().expect("fixture id").to_string();
    std::fs::create_dir_all(&config.paths.sessions_dir).expect("sessions dir");
    std::fs::write(
        config.paths.sessions_dir.join(format!("{id}.json")),
        record.to_string(),
    )
    .expect("install fixture");

    let app = Arc::new(build_engine(config).expect("build_engine"));
    let events = app
        .open_session(
            Some(id.clone()),
            "anthropic".to_string(),
            "claude-sonnet-4-5".to_string(),
            work,
        )
        .await
        .expect("open_session");
    let messages = events
        .into_iter()
        .find_map(|event| match event {
            ServerEvent::SessionOpened { messages, .. } => Some(messages),
            _ => None,
        })
        .expect("SessionOpened");
    (app, id, messages)
}

/// Send a user message on a resumed fixture session and return the request
/// the provider received.
async fn first_request_after(app: &Arc<Engine>, id: &str, message: &str) -> ProviderRequest {
    let (provider, requests) = FnProvider::new(|_, _| text("back"));
    app.providers.set_default_provider(provider).await;
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    app.clone()
        .send_message(
            id,
            vec![ContentBlock::Text {
                text: message.to_string(),
            }],
            tx,
            CancellationToken::new(),
        )
        .await
        .expect("send_message");
    let request = requests.lock().unwrap().first().cloned();
    request.expect("the turn reached the provider")
}

/// Regression, with a saved-session fixture: the daemon restarted while a
/// turn waited for approval. Pending approvals live in memory only, so the
/// saved session holds two tool calls with no result, and the next provider
/// request used to be rejected. Loading the session answers both.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resumed_session_answers_calls_left_open_by_a_restart() {
    let (app, id, opened) = open_fixture(RESTART_DURING_APPROVAL).await;

    for call in ["call_read", "call_build"] {
        assert_eq!(
            results_in(&opened, call),
            vec![(INTERRUPTED_TOOL_RESULT.to_string(), true)],
            "{call} must be answered as interrupted in the opened transcript"
        );
    }
    // The repair is saved, not redone on every open.
    let saved = app.store().load(&id).await.expect("session persisted");
    assert_eq!(results_in(&saved.messages, "call_read").len(), 1);
    assert_eq!(results_in(&saved.messages, "call_build").len(), 1);
    // Nothing is left pending from the previous daemon's approval.
    assert!(app.pending_approvals().lock().await.is_empty());

    let request = first_request_after(&app, &id, "sorry, I had to restart").await;
    assert_every_tool_call_is_answered(&request.messages);
    // Past the notes (the runtime's skills note), the new message is last.
    assert!(
        matches!(
            request
                .messages
                .iter()
                .rev()
                .find(|m| m.role != Role::Note)
                .map(|m| m.role),
            Some(Role::User)
        ),
        "the new message is the last thing the model sees"
    );
}

/// Regression, with a saved-session fixture: the daemon died while the
/// second tool of a batch ran, and the user then typed twice into the dead
/// turn. The finished call keeps its real result; only the lost one is
/// answered, ahead of the user messages that followed it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resumed_session_answers_a_call_lost_mid_tool() {
    let (app, id, opened) = open_fixture(CRASH_MID_TOOL).await;

    assert_eq!(
        results_in(&opened, "call_notes"),
        vec![("remember to run the tests".to_string(), false)],
        "a result that was recorded is kept as it was"
    );
    assert_eq!(
        results_in(&opened, "call_tests"),
        vec![(INTERRUPTED_TOOL_RESULT.to_string(), true)]
    );
    let roles: Vec<Role> = opened.iter().map(|m| m.role).collect();
    assert_eq!(
        roles,
        vec![
            Role::User,
            Role::Assistant,
            Role::Tool,
            Role::Tool,
            Role::User,
            Role::User
        ],
        "the synthetic result sits with its call, before the later user messages"
    );

    let request = first_request_after(&app, &id, "third try").await;
    assert_every_tool_call_is_answered(&request.messages);
}

/// The same repair runs before every provider request, for a live session
/// that never went through a load. Here a new user message arrives while an
/// approval is still pending: the message supersedes it, the calls are
/// answered as interrupted ahead of the message, and a late answer to the
/// old approval runs nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn new_message_supersedes_a_pending_approval() {
    let (provider, requests) = FnProvider::new(|call, _| match call {
        0 => tool_calls(&[
            ("call-shell", "shell", json!({ "command": "touch ran" })),
            ("call-read", "read_file", json!({ "path": "note.txt" })),
        ]),
        _ => text("ok"),
    });
    let s = test_session(fake_config(), provider, "regular", "").await;
    std::fs::write(s.work.join("note.txt"), "hello").expect("seed note");

    let events = s.send("go", CancellationToken::new()).await;
    let (items, _) = approval_request(&events).expect("the shell call needs approval");
    let stale_decisions = approve_all(items);
    assert_eq!(s.pending_approval_count().await, 1);
    assert!(s.app.held_tools().lock().await.contains_key(&s.id));

    // The user types instead of answering.
    s.send(
        "never mind, just tell me the time",
        CancellationToken::new(),
    )
    .await;

    let request = requests.lock().unwrap()[1].clone();
    assert_every_tool_call_is_answered(&request.messages);
    for call in ["call-shell", "call-read"] {
        assert_eq!(
            s.result_of(call).await,
            (INTERRUPTED_TOOL_RESULT.to_string(), true)
        );
    }
    assert_eq!(
        s.pending_approval_count().await,
        0,
        "the approval is dropped"
    );
    assert!(
        !s.app.held_tools().lock().await.contains_key(&s.id),
        "so are the calls held with it"
    );

    // A late answer to the old prompt is refused and runs nothing.
    let (result, _) = s.answer(stale_decisions).await;
    let err = result.expect_err("nothing is pending any more");
    assert!(
        err.to_string().contains("no tool approval is pending"),
        "{err}"
    );
    assert!(
        !s.work.join("ran").exists(),
        "a superseded call must never run"
    );
    assert_eq!(s.results_of("call-shell").await.len(), 1);
    assert_eq!(
        requests.lock().unwrap().len(),
        2,
        "a refused answer must not call the model"
    );
}

/// A client that went away while its approval prompt was up resumes the
/// session against the same daemon. The calls are answered on load, so the
/// approval the daemon still holds for them is dropped with its held calls.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reopening_a_session_drops_its_pending_approval() {
    let (provider, _) = FnProvider::new(|call, _| match call {
        0 => tool_calls(&[
            ("call-shell", "shell", json!({ "command": "touch ran" })),
            ("call-read", "read_file", json!({ "path": "note.txt" })),
        ]),
        _ => text("ok"),
    });
    let s = test_session(fake_config(), provider, "regular", "").await;
    std::fs::write(s.work.join(".git"), "gitdir: x\n").expect("git marker");

    let events = s.send("go", CancellationToken::new()).await;
    let (items, _) = approval_request(&events).expect("the shell call needs approval");
    let stale_decisions = approve_all(items);
    assert_eq!(s.pending_approval_count().await, 1);

    let opened = s
        .app
        .open_session(
            Some(s.id.clone()),
            "anthropic".to_string(),
            "claude-sonnet-4-5".to_string(),
            s.work.to_string_lossy().to_string(),
        )
        .await
        .expect("open_session");
    let messages = opened
        .into_iter()
        .find_map(|event| match event {
            ServerEvent::SessionOpened { messages, .. } => Some(messages),
            _ => None,
        })
        .expect("SessionOpened");

    for call in ["call-shell", "call-read"] {
        assert_eq!(
            results_in(&messages, call),
            vec![(INTERRUPTED_TOOL_RESULT.to_string(), true)]
        );
    }
    assert_eq!(s.pending_approval_count().await, 0);
    assert!(!s.app.held_tools().lock().await.contains_key(&s.id));

    let (result, _) = s.answer(stale_decisions).await;
    result.expect_err("the old approval can no longer be granted");
    assert!(!s.work.join("ran").exists());
}

// ---------------------------------------------------------------------------
// 4. Reading spilled output back
// ---------------------------------------------------------------------------

/// The spill file a truncation note in `request` points at.
fn spill_path_named_in(request: &ProviderRequest) -> Option<String> {
    request
        .messages
        .iter()
        .flat_map(|m| m.content.iter())
        .filter_map(|block| match block {
            ContentBlock::ToolResult { output, .. } => {
                let (_, rest) = output.split_once("full output saved to ")?;
                let (path, _) = rest.split_once(';')?;
                Some(path.to_string())
            }
            _ => None,
        })
        .next_back()
}

/// Regression: the truncation note told the model to read the spill file
/// back, but `read_file` refused it as outside the working directory. The
/// session's own spill files are now readable, page by page, and nothing
/// else outside the workspace is, another session's spill file included.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn spilled_output_can_be_paged_through_with_read_file() {
    let mut config = fake_config();
    config.settings.max_tool_result_chars = 2_000;
    let foreign = config
        .paths
        .data_dir
        .join("another-session")
        .join("call-x.txt");
    std::fs::create_dir_all(foreign.parent().unwrap()).expect("foreign spill dir");
    std::fs::write(&foreign, "not yours").expect("foreign spill file");
    let foreign_path = foreign.display().to_string();

    let (provider, _) = FnProvider::new(move |call, request| match call {
        0 => tool_calls(&[("call-seq", "shell", json!({ "command": "seq 1 3000" }))]),
        1 => {
            // What the model would do: take the path from the note.
            let path = spill_path_named_in(request).expect("the note names the spill file");
            tool_calls(&[
                (
                    "call-middle",
                    "read_file",
                    json!({ "path": path, "offset": 1500, "limit": 3 }),
                ),
                (
                    "call-end",
                    "read_file",
                    json!({ "path": path, "offset": 3000, "limit": 100 }),
                ),
            ])
        }
        // Another session's spill file is outside the workspace. Allow mode
        // allows outside paths by default, so a rule refuses them here. The
        // call is its own batch: a refusal rejects the whole batch.
        2 => tool_calls(&[("call-foreign", "read_file", json!({ "path": foreign_path }))]),
        _ => text("done"),
    });
    let refuse_outside = r#"
rb.permissions.get_mode("dangerous"):deny({ id = "refuse-outside", when = { tool = "path_scope" } })
"#;
    let s = test_session(config, provider, "dangerous", refuse_outside).await;

    s.send("count to 3000", CancellationToken::new()).await;

    let (output, is_error) = s.result_of("call-seq").await;
    assert!(!is_error && output.contains("[tool output truncated:"));
    let spill = s.app.store().tool_output_dir(&s.id).join("call-seq.txt");
    assert!(spill.exists(), "output spilled under the session's own dir");

    // The spill file is the full shell result: two header lines, 3000
    // numbers, then the stderr section. 3005 lines in all.
    let (output, is_error) = s.result_of("call-middle").await;
    assert!(!is_error, "a spill file must be readable: {output}");
    assert!(output.contains("1500\t1498\n"), "got: {output}");
    assert!(
        output.contains("showing lines 1500-1502 of 3005"),
        "got: {output}"
    );
    let (output, is_error) = s.result_of("call-end").await;
    assert!(!is_error, "the last page must be readable: {output}");
    assert!(output.contains("3002\t3000\n"), "got: {output}");
    assert!(
        output.contains("showing lines 3000-3005 of 3005"),
        "got: {output}"
    );

    let (output, is_error) = s.result_of("call-foreign").await;
    assert!(is_error, "another session's spill file stays out of reach");
    assert!(output.contains("outside the workspace"), "got: {output}");
}

// ---------------------------------------------------------------------------
// 5. Denials
// ---------------------------------------------------------------------------

/// Regression: a denial said only "Tool request denied." and carried no
/// reason. The denied call's result now says the user denied it and quotes
/// their reason, the rest of the batch is answered too, nothing runs, and
/// the turn ends without another model call.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn denied_call_records_the_users_reason_and_ends_the_turn() {
    let (provider, requests) = FnProvider::new(|call, _| match call {
        0 => tool_calls(&[
            ("call-rm", "shell", json!({ "command": "touch ran" })),
            ("call-read", "read_file", json!({ "path": "note.txt" })),
        ]),
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "regular", "").await;
    std::fs::write(s.work.join("note.txt"), "hello").expect("seed note");

    let events = s.send("clean up", CancellationToken::new()).await;
    let (items, held) = approval_request(&events).expect("the shell call needs approval");
    assert_eq!(held.len(), 1);
    let decisions = HashMap::from([(
        items[0].approval_id.clone(),
        ApprovalDecision::deny_with_reason("keep the build output, I still need it"),
    )]);

    let (result, events) = s.answer(decisions).await;
    result.expect("handle_batch_approval");

    let (output, is_error) = s.result_of("call-rm").await;
    assert!(is_error);
    assert!(output.contains("denied by the user"), "got: {output}");
    assert!(
        output.contains("keep the build output, I still need it"),
        "the reason must reach the model: {output}"
    );
    // The held read does not run either: batches are all or nothing.
    let (output, is_error) = s.result_of("call-read").await;
    assert!(is_error && output.contains("not approved"), "got: {output}");
    assert!(!s.work.join("ran").exists(), "a denied call must not run");

    assert_eq!(
        requests.lock().unwrap().len(),
        1,
        "a denial ends the turn; the model is not called again"
    );
    assert!(
        events
            .iter()
            .any(|event| matches!(event, ServerEvent::TurnCancelled { .. })),
        "the client is told the turn ended"
    );
    assert_eq!(s.pending_approval_count().await, 0);
    assert_eq!(
        s.hook_lines(),
        vec!["turn.complete approval_needed", "turn.complete denied"],
        "no tool hook fires for a call that did not run"
    );

    // The saved session is valid for the user's next message.
    let saved = s.app.store().load(&s.id).await.expect("session persisted");
    assert_eq!(results_in(&saved.messages, "call-rm").len(), 1);
    assert_eq!(results_in(&saved.messages, "call-read").len(), 1);
}

/// A denial the user wrote words for and asked to continue on does not end
/// the turn: the batch settles as any denial does, and the model's next
/// request carries the reason as the call's result. The client is not told
/// the turn was cancelled, because it was not.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_denial_with_the_users_reason_continues_the_turn() {
    let (provider, requests) = FnProvider::new(|call, _| match call {
        0 => tool_calls(&[
            ("call-rm", "shell", json!({ "command": "touch ran" })),
            ("call-read", "read_file", json!({ "path": "note.txt" })),
        ]),
        _ => text("keeping the build output"),
    });
    let s = test_session(fake_config(), provider, "regular", "").await;
    std::fs::write(s.work.join("note.txt"), "hello").expect("seed note");

    let events = s.send("clean up", CancellationToken::new()).await;
    let (items, _) = approval_request(&events).expect("the shell call needs approval");
    let reason = "keep the build output, I still need it";
    let decisions = HashMap::from([(
        items[0].approval_id.clone(),
        ApprovalDecision::deny_and_continue(reason),
    )]);

    let (result, events) = s.answer(decisions).await;
    result.expect("handle_batch_approval");

    assert!(!s.work.join("ran").exists(), "a denied call must not run");
    let (output, is_error) = s.result_of("call-read").await;
    assert!(is_error && output.contains("not approved"), "got: {output}");

    let second = {
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 2, "the model answers the denial");
        requests[1].clone()
    };
    assert_every_tool_call_is_answered(&second.messages);
    let sent = second
        .messages
        .iter()
        .flat_map(|message| message.content.iter())
        .find_map(|block| match block {
            ContentBlock::ToolResult {
                tool_use_id,
                output,
                ..
            } if tool_use_id == "call-rm" => Some(output.clone()),
            _ => None,
        })
        .expect("the second request carries the denied call's result");
    assert!(sent.contains("denied by the user"), "got: {sent}");
    assert!(
        sent.contains(reason),
        "the reason must reach the model: {sent}"
    );

    assert!(
        !events
            .iter()
            .any(|event| matches!(event, ServerEvent::TurnCancelled { .. })),
        "a turn that goes on is not cancelled"
    );
    assert!(
        !s.hook_lines()
            .iter()
            .any(|line| line == "turn.complete denied"),
        "the turn did not end as denied: {:?}",
        s.hook_lines()
    );
    assert_eq!(s.pending_approval_count().await, 0);
}

/// A batch that is part approved and part denied with a reason runs none of
/// it. The approved call is told another call was not approved, the denied
/// one gets the reason, and the turn goes on because of the reason.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_partly_approved_batch_with_a_reason_runs_nothing_and_continues() {
    let (provider, requests) = FnProvider::new(|call, _| match call {
        0 => tool_calls(&[
            ("call-one", "shell", json!({ "command": "touch one" })),
            ("call-two", "shell", json!({ "command": "touch two" })),
        ]),
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "regular", "").await;

    let events = s.send("go", CancellationToken::new()).await;
    let (items, _) = approval_request(&events).expect("both shell calls need approval");
    let decisions = items
        .iter()
        .map(|item| {
            let decision = if item.args["command"] == "touch one" {
                ApprovalDecision::approve_once()
            } else {
                ApprovalDecision::deny_and_continue("use a different file name")
            };
            (item.approval_id.clone(), decision)
        })
        .collect();

    let (result, _) = s.answer(decisions).await;
    result.expect("handle_batch_approval");

    let (output, is_error) = s.result_of("call-one").await;
    assert!(is_error && output.contains("not approved"), "got: {output}");
    let (output, is_error) = s.result_of("call-two").await;
    assert!(
        is_error && output.contains("use a different file name"),
        "got: {output}"
    );
    assert!(!s.work.join("one").exists() && !s.work.join("two").exists());
    assert_eq!(requests.lock().unwrap().len(), 2, "the turn went on");
}

/// A reason alone does not continue the turn: a client that answers for no
/// one (a headless run, an interrupt) denies with words and wants the turn
/// over. So does a request to continue with nothing to say.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_denial_that_does_not_ask_to_continue_ends_the_turn() {
    let wants_continue_without_words = ApprovalDecision {
        continue_turn: true,
        ..ApprovalDecision::deny()
    };
    for decision in [
        ApprovalDecision::deny_with_reason("the run was stopped"),
        wants_continue_without_words,
    ] {
        let (provider, requests) = FnProvider::new(|call, _| match call {
            0 => tool_calls(&[("call-rm", "shell", json!({ "command": "touch ran" }))]),
            _ => text("done"),
        });
        let s = test_session(fake_config(), provider, "regular", "").await;
        let events = s.send("go", CancellationToken::new()).await;
        let (items, _) = approval_request(&events).expect("the shell call needs approval");
        let decisions = HashMap::from([(items[0].approval_id.clone(), decision)]);

        let (result, events) = s.answer(decisions).await;
        result.expect("handle_batch_approval");

        assert_eq!(requests.lock().unwrap().len(), 1, "the turn ended");
        assert!(
            events
                .iter()
                .any(|event| matches!(event, ServerEvent::TurnCancelled { .. }))
        );
    }
}

/// A response that leaves a pending call undecided approves nothing: the
/// batch is atomic, so no call runs and each one is answered.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn approval_response_missing_a_decision_runs_nothing() {
    let (provider, requests) = FnProvider::new(|call, _| match call {
        0 => tool_calls(&[
            ("call-one", "shell", json!({ "command": "touch one" })),
            ("call-two", "shell", json!({ "command": "touch two" })),
        ]),
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "regular", "").await;

    let events = s.send("go", CancellationToken::new()).await;
    let (items, _) = approval_request(&events).expect("both shell calls need approval");
    assert_eq!(items.len(), 2);
    let approved_id = items
        .iter()
        .find(|item| item.args["command"] == "touch one")
        .expect("item for call-one")
        .approval_id
        .clone();
    let decisions = HashMap::from([(approved_id, ApprovalDecision::approve_once())]);

    let (result, _) = s.answer(decisions).await;
    result.expect("handle_batch_approval");

    let (output, is_error) = s.result_of("call-one").await;
    assert!(is_error && output.contains("not approved"), "got: {output}");
    let (output, is_error) = s.result_of("call-two").await;
    assert!(is_error && output.contains("no decision"), "got: {output}");
    assert!(!s.work.join("one").exists() && !s.work.join("two").exists());
    assert_eq!(s.pending_approval_count().await, 0);
    assert_eq!(requests.lock().unwrap().len(), 1);
}

// ---------------------------------------------------------------------------
// Approval requests and the turn lifecycle
// ---------------------------------------------------------------------------

/// A spawn is a tool call like any other: in a batch with a call that needs
/// approval it waits with the batch, held, and runs once the batch is
/// approved, with its hooks around it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_spawn_in_a_batch_that_asks_waits_for_the_approval() {
    let (provider, requests) = FnProvider::new(|call, _| match call {
        0 => tool_calls(&[
            (
                "call-spawn",
                "spawn",
                json!({ "agent": "explore", "background": false, "task": "look around" }),
            ),
            ("call-shell", "shell", json!({ "command": "echo hi" })),
        ]),
        // The child's only request.
        1 => text("scouted"),
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "regular", "").await;

    let events = s.send("go", CancellationToken::new()).await;
    let (items, held) = approval_request(&events).expect("the shell call asks");
    assert_eq!(items.len(), 1);
    assert_eq!(held.len(), 1);
    assert_eq!(
        held[0].tool_name, "spawn",
        "the spawn is held with the batch"
    );
    assert_eq!(
        requests.lock().unwrap().len(),
        1,
        "no child starts before the batch is approved"
    );

    let (result, _) = s.answer(approve_all(items)).await;
    result.expect("handle_batch_approval");
    let (output, is_error) = s.result_of("call-spawn").await;
    assert!(!is_error);
    let payload: serde_json::Value = serde_json::from_str(&output).expect("payload json");
    assert_eq!(payload["output"], "scouted", "{output}");
    assert_eq!(payload["status"], "completed", "{output}");
    let (output, is_error) = s.result_of("call-shell").await;
    assert!(!is_error && output.contains("hi"), "got: {output}");
    assert_eq!(
        s.hook_lines(),
        vec![
            "turn.complete approval_needed",
            "tool.call spawn call-spawn",
            // The child's turn shares its parent's hooks.
            "turn.complete end_turn",
            "tool.result spawn call-spawn success",
            "tool.call shell call-shell",
            "tool.result shell call-shell success",
            "turn.complete end_turn",
        ],
    );
    assert_eq!(requests.lock().unwrap().len(), 3);
}

/// `TurnReady` tells a client to submit its queued input. Sent while a turn
/// is only paused for approval, that input would take the approval's place.
#[tokio::test]
async fn turn_ready_is_held_back_while_an_approval_is_pending() {
    let app = Arc::new(build_engine(fake_config()).expect("build_engine"));
    let session = SessionRecord::new("anthropic", "claude-sonnet-4-5", "/tmp");
    let id = session.id.clone();
    app.insert_session_for_test(session).await;
    install_test_runtime(&app, &id).await;
    let bus = Arc::new(SessionBus::new(&id));
    app.insert_bus_for_test(&id, bus.clone()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    bus.attach(tx);

    app.pending_approvals().lock().await.insert(
        "ap-1".to_string(),
        PendingApproval {
            session_id: id.clone(),
            standing: true,
            tool_use_id: "call-1".to_string(),
            tool_name: "shell".to_string(),
            args: json!({ "command": "true" }),
            tool_asked: true,
            scope: Vec::new(),
            settled: Vec::new(),
            turn: None,
        },
    );
    app.announce_turn_ready(&bus, &id).await;
    assert!(
        rx.try_recv().is_err(),
        "no TurnReady while the session waits for an approval"
    );

    app.pending_approvals().lock().await.clear();
    app.announce_turn_ready(&bus, &id).await;
    // The turn's result goes first, then the session is idle.
    let result = rx.try_recv().expect("the turn's result");
    assert!(matches!(
        result.as_ref(),
        rb_ipc::ServerMessage::Event(rb_ipc::stream::SessionEvent {
            event: rb_ipc::stream::Event::Result(_),
            ..
        })
    ));
    let event = rx.try_recv().expect("TurnReady once nothing is pending");
    assert!(matches!(
        event.to_server_events().as_slice(),
        [ServerEvent::TurnReady { session_id }] if session_id == &id
    ));
}

/// Held tools belong to one batch. A later batch with none must clear what
/// an unanswered earlier batch left, and closing the session clears them
/// too, or a later approval would run stale calls.
#[tokio::test]
async fn held_tools_do_not_outlive_their_batch() {
    let app = Arc::new(build_engine(fake_config()).expect("build_engine"));
    let session = SessionRecord::new("anthropic", "claude-sonnet-4-5", "/tmp");
    let id = session.id.clone();
    app.insert_session_for_test(session).await;
    let batch = |held: Vec<HeldCall>| TurnOutcome::AwaitingApproval {
        asks: Vec::new(),
        held,
    };
    let held = vec![HeldCall {
        policy_key: "regular".into(),
        repo_programs_off: false,
        reviewed: None,
        info: HeldToolInfo {
            tool_use_id: "call-read".to_string(),
            tool_name: "read_file".to_string(),
            args: json!({ "path": "x.txt" }),
        },
        settled: Vec::new(),
    }];

    app.record_turn_outcome(&id, batch(held.clone())).await;
    assert!(app.held_tools().lock().await.contains_key(&id));
    app.record_turn_outcome(&id, batch(Vec::new())).await;
    assert!(
        !app.held_tools().lock().await.contains_key(&id),
        "a batch with no held tools replaces the earlier stash"
    );

    app.record_turn_outcome(&id, batch(held)).await;
    app.close_session(&id).await.expect("close_session");
    assert!(
        !app.held_tools().lock().await.contains_key(&id),
        "closing the session drops its held tools"
    );
}

/// Held auto-allow is not a user approval: changing modes while the card is
/// open must not grant the old policy's unexecuted calls.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_mode_change_invalidates_held_calls_but_not_explicit_approvals() {
    let (provider, _) = FnProvider::new(|call, _| match call {
        0 => tool_calls(&[
            ("call-read", "read_file", json!({ "path": "x.txt" })),
            ("call-shell", "shell", json!({ "command": "echo approved" })),
        ]),
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "regular", "").await;
    std::fs::write(s.work.join("x.txt"), "hello").unwrap();
    let events = s.send("go", CancellationToken::new()).await;
    let (items, held) = approval_request(&events).expect("shell asks");
    assert_eq!(held.len(), 1);
    s.app
        .set_permission_mode(&s.id, "plan".into())
        .await
        .unwrap();
    s.answer(HashMap::from([(
        items[0].approval_id.clone(),
        ApprovalDecision::approve_once(),
    )]))
    .await
    .0
    .expect("approval continuation");
    let (read, error) = s.result_of("call-read").await;
    assert!(error && read.contains("mode changed"), "{read}");
    let (shell, error) = s.result_of("call-shell").await;
    assert!(!error && shell.contains("approved"), "{shell}");
}
