//! Tests for workspace roots and the path-scope approval: what a file tool
//! may touch outside the working directory, and who decides.
//!
//! They drive the daemon's own entry points (`send_message`,
//! `handle_batch_approval`, `add_workspace_root`, `open_session_with_dirs`)
//! against a scripted provider, the real file tools, store, and permission
//! engine.

use super::tool_exec::{approval_request, approve_all};
use super::*;
use crate::testing::{FnProvider, TestSession, fake_config, test_session, text, tool_calls};
use rb_ipc::{BatchApprovalItem, WorkspaceRootOrigin};
use rb_tools::scope::{PathAccess, RootAccess, WorkspaceRoot};
use serde_json::json;
use std::path::{Path, PathBuf};

/// A directory next to where test sessions work (the system temp directory),
/// not inside any of them, with `f.txt` ("outside secret") in it. Canonical.
fn outside_dir() -> PathBuf {
    let dir = std::fs::canonicalize(crate::testing::scratch_dir()).expect("canonical");
    std::fs::write(dir.join("f.txt"), "outside secret").expect("seed f.txt");
    dir
}

fn path_of(dir: &Path, name: &str) -> String {
    dir.join(name).to_string_lossy().to_string()
}

fn answer_with(
    items: &[BatchApprovalItem],
    scope: ApprovalScope,
) -> HashMap<String, ApprovalDecision> {
    items
        .iter()
        .map(|item| {
            (
                item.approval_id.clone(),
                ApprovalDecision {
                    scope,
                    ..ApprovalDecision::approve_once()
                },
            )
        })
        .collect()
}

async fn roots_of(s: &TestSession) -> Vec<WorkspaceRoot> {
    s.handle.lock().await.workspace_roots.clone()
}

fn is_ok(result: &(String, bool)) -> bool {
    !result.1
}

fn first_info(events: &[ServerEvent]) -> Vec<(String, bool, WorkspaceRootOrigin)> {
    events
        .iter()
        .find_map(|event| match event {
            ServerEvent::WorkspaceRoots { roots, .. } => Some(
                roots
                    .iter()
                    .map(|r| (r.path.clone(), r.writable, r.origin))
                    .collect(),
            ),
            _ => None,
        })
        .expect("a WorkspaceRoots event")
}

fn notice_of(events: &[ServerEvent]) -> String {
    events
        .iter()
        .find_map(|event| match event {
            ServerEvent::WorkspaceRoots { notice, .. } => notice.clone(),
            _ => None,
        })
        .expect("a WorkspaceRoots notice")
}

// ---------------------------------------------------------------------------
// Approval outcomes
// ---------------------------------------------------------------------------

/// A read outside the workspace asks, naming the directory. Allowing it once
/// runs the call and changes nothing: the next read there asks again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reading_outside_asks_and_allow_once_does_not_stick() {
    let outside = outside_dir();
    let file = path_of(&outside, "f.txt");
    let (provider, _) = FnProvider::new(move |call, _| match call {
        0 => tool_calls(&[("r1", "read_file", json!({ "path": file }))]),
        2 => tool_calls(&[("r2", "read_file", json!({ "path": file }))]),
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "regular", "").await;

    let events = s.send("look", CancellationToken::new()).await;
    let (items, _) = approval_request(&events).expect("the read needs approval");
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].tool_name, "read_file");
    assert!(
        items[0].reason.contains("outside the workspace"),
        "{}",
        items[0].reason
    );
    assert!(
        items[0].reason.contains(outside.to_str().unwrap()),
        "the card names the directory: {}",
        items[0].reason
    );
    assert!(s.results_of("r1").await.is_empty(), "nothing ran yet");

    let (result, _) = s.answer(approve_all(items)).await;
    result.expect("handle_batch_approval");
    let (output, is_error) = s.result_of("r1").await;
    assert!(!is_error, "{output}");
    assert!(output.contains("outside secret"), "{output}");
    assert!(roots_of(&s).await.is_empty(), "allow once adds no root");

    let events = s.send("again", CancellationToken::new()).await;
    assert!(
        approval_request(&events).is_some(),
        "the same read asks again after allow once"
    );
}

/// "Allow for the session" adds the directory as a read-only root of the
/// session. Reads there stop asking. A write there is a separate decision.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn allow_for_the_session_adds_a_read_root_and_writes_still_ask() {
    let outside = outside_dir();
    std::fs::write(outside.join("g.txt"), "second").unwrap();
    let first = path_of(&outside, "f.txt");
    let second = path_of(&outside, "g.txt");
    let new_file = path_of(&outside, "new.txt");
    let (provider, _) = FnProvider::new(move |call, _| match call {
        0 => tool_calls(&[("r1", "read_file", json!({ "path": first }))]),
        2 => tool_calls(&[("r2", "read_file", json!({ "path": second }))]),
        4 => tool_calls(&[(
            "w1",
            "write_file",
            json!({ "path": new_file, "content": "body" }),
        )]),
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "regular", "").await;

    let events = s.send("look", CancellationToken::new()).await;
    let (items, _) = approval_request(&events).expect("ask");
    let (result, _) = s.answer(answer_with(items, ApprovalScope::Session)).await;
    result.expect("answer");
    assert!(is_ok(&s.result_of("r1").await));

    assert_eq!(
        roots_of(&s).await,
        vec![WorkspaceRoot {
            path: outside.to_string_lossy().to_string(),
            access: RootAccess::Read,
        }]
    );
    // No standing rule for the tool: only the directory was settled.
    let engine = s.app.get_runtime(&s.id).await.unwrap().engine.clone();
    assert!(engine.list_standing_allows().is_empty());

    // Another file in the same directory: no question.
    let events = s.send("second", CancellationToken::new()).await;
    assert!(approval_request(&events).is_none(), "{events:?}");
    let (output, is_error) = s.result_of("r2").await;
    assert!(!is_error && output.contains("second"), "{output}");

    // A write there asks.
    let events = s.send("write", CancellationToken::new()).await;
    let (items, _) = approval_request(&events).expect("a write asks");
    assert_eq!(items[0].tool_name, "write_file");
    assert!(items[0].reason.contains("write"), "{}", items[0].reason);
    assert!(
        !outside.join("new.txt").exists(),
        "not written before the answer"
    );
}

/// A write outside, allowed for the session, adds a read and write root and
/// a standing allow for the tool. The standing allow stays inside the roots:
/// a write in another outside directory still asks.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn allow_a_write_for_the_session_opens_the_directory_and_nothing_else() {
    let outside = outside_dir();
    let elsewhere = outside_dir();
    let one = path_of(&outside, "one.txt");
    let two = path_of(&outside, "two.txt");
    let three = path_of(&elsewhere, "three.txt");
    let (provider, _) = FnProvider::new(move |call, _| match call {
        0 => tool_calls(&[(
            "w1",
            "write_file",
            json!({ "path": one, "content": "body" }),
        )]),
        2 => tool_calls(&[(
            "w2",
            "write_file",
            json!({ "path": two, "content": "body" }),
        )]),
        4 => tool_calls(&[(
            "w3",
            "write_file",
            json!({ "path": three, "content": "body" }),
        )]),
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "regular", "").await;

    let events = s.send("write", CancellationToken::new()).await;
    let (items, _) = approval_request(&events).expect("ask");
    assert!(items[0].reason.contains("write"), "{}", items[0].reason);
    let (result, _) = s.answer(answer_with(items, ApprovalScope::Session)).await;
    result.expect("answer");
    assert!(is_ok(&s.result_of("w1").await));
    assert_eq!(
        std::fs::read_to_string(outside.join("one.txt")).unwrap(),
        "body"
    );
    assert_eq!(
        roots_of(&s).await,
        vec![WorkspaceRoot {
            path: outside.to_string_lossy().to_string(),
            access: RootAccess::ReadWrite,
        }]
    );

    // The tool is allowed and the directory is open: no question.
    let events = s.send("again", CancellationToken::new()).await;
    assert!(approval_request(&events).is_none(), "{events:?}");
    assert!(is_ok(&s.result_of("w2").await));
    assert!(outside.join("two.txt").exists());

    // The standing allow for write_file does not open another directory.
    let events = s.send("elsewhere", CancellationToken::new()).await;
    assert!(approval_request(&events).is_some());
    assert!(!elsewhere.join("three.txt").exists());
}

/// "Allow for the project" persists a directory allow. A session opened later
/// in the same project loads it and reads there without a question.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn allow_for_the_project_is_remembered_by_the_next_session() {
    let outside = outside_dir();
    let file = path_of(&outside, "f.txt");
    let file_again = file.clone();
    let (provider, _) = FnProvider::new(move |call, _| match call {
        0 => tool_calls(&[("r1", "read_file", json!({ "path": file }))]),
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "regular", "").await;

    let events = s.send("look", CancellationToken::new()).await;
    let (items, _) = approval_request(&events).expect("ask");
    let (result, _) = s.answer(answer_with(items, ApprovalScope::Project)).await;
    result.expect("answer");
    assert!(is_ok(&s.result_of("r1").await));

    // The rule sits in the entry of the project the session works in.
    let state: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&s.app.paths.state_path).unwrap()).unwrap();
    let projects = state["projects"].as_object().expect("projects");
    assert_eq!(projects.len(), 1, "{state}");
    let (root, project) = projects.iter().next().unwrap();
    assert_eq!(
        std::path::Path::new(root),
        rb_tools::workspace::project_root(&s.work),
        "keyed by the project root"
    );
    let stored = project["permission_rules"].to_string();
    assert!(stored.contains("path_scope"), "{stored}");
    assert!(stored.contains(outside.to_str().unwrap()), "{stored}");
    assert!(
        !s.app.paths.data_dir.join("approvals").exists(),
        "no approvals directory any more"
    );

    // A fresh session in the same project.
    let (provider2, _) = FnProvider::new(move |call, _| match call {
        0 => tool_calls(&[("r2", "read_file", json!({ "path": file_again }))]),
        _ => text("done"),
    });
    s.app.providers.set_default_provider(provider2).await;
    let events = s
        .app
        .open_session(
            None,
            "anthropic".to_string(),
            "claude-sonnet-4-5".to_string(),
            s.work.to_string_lossy().to_string(),
        )
        .await
        .expect("open_session");
    let new_id = events
        .iter()
        .find_map(|e| match e {
            ServerEvent::SessionOpened { session_id, .. } => Some(session_id.clone()),
            _ => None,
        })
        .expect("SessionOpened");
    let listed = first_info(&events);
    assert!(
        listed
            .iter()
            .any(|(path, _, origin)| path == outside.to_str().unwrap()
                && *origin == WorkspaceRootOrigin::Project),
        "the project directory is listed: {listed:?}"
    );

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let approval = s
        .app
        .clone()
        .send_message(
            &new_id,
            vec![ContentBlock::Text {
                text: "look".to_string(),
            }],
            tx,
            CancellationToken::new(),
        )
        .await
        .expect("send_message");
    let mut turn = Vec::new();
    while let Ok(event) = rx.try_recv() {
        turn.push(event);
    }
    turn.extend(approval);
    assert!(approval_request(&turn).is_none(), "{turn:?}");
    let record = s.app.get_session(&new_id).await.unwrap();
    let record = record.lock().await;
    let output = record
        .messages
        .iter()
        .flat_map(|m| m.content.iter())
        .find_map(|b| match b {
            ContentBlock::ToolResult {
                tool_use_id,
                output,
                ..
            } if tool_use_id == "r2" => Some(output.clone()),
            _ => None,
        })
        .expect("r2 ran");
    assert!(output.contains("outside secret"), "{output}");
}

/// A denial tells the model the path is outside the workspace and that the
/// user can add it, and carries the user's reason.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_denied_directory_tells_the_model_how_the_user_can_add_it() {
    let outside = outside_dir();
    let file = path_of(&outside, "f.txt");
    let (provider, _) = FnProvider::new(move |call, _| match call {
        0 => tool_calls(&[("r1", "read_file", json!({ "path": file }))]),
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "regular", "").await;

    let events = s.send("look", CancellationToken::new()).await;
    let (items, _) = approval_request(&events).expect("ask");
    let decisions = HashMap::from([(
        items[0].approval_id.clone(),
        ApprovalDecision::deny_with_reason("not that directory"),
    )]);
    let (result, _) = s.answer(decisions).await;
    result.expect("answer");

    let (output, is_error) = s.result_of("r1").await;
    assert!(is_error);
    assert!(output.contains("outside the workspace"), "{output}");
    assert!(
        output.contains(&format!("/add-dir {}", outside.display())),
        "{output}"
    );
    assert!(output.contains("not that directory"), "{output}");
    assert!(roots_of(&s).await.is_empty());
}

// ---------------------------------------------------------------------------
// Modes and rules
// ---------------------------------------------------------------------------

/// Dangerous mode allows by default, outside paths included.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dangerous_mode_reads_outside_without_asking() {
    let outside = outside_dir();
    let file = path_of(&outside, "f.txt");
    let (provider, _) = FnProvider::new(move |call, _| match call {
        0 => tool_calls(&[("r1", "read_file", json!({ "path": file }))]),
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "dangerous", "").await;

    let events = s.send("look", CancellationToken::new()).await;
    assert!(approval_request(&events).is_none());
    let (output, is_error) = s.result_of("r1").await;
    assert!(!is_error && output.contains("outside secret"), "{output}");
}

/// Plan mode asks before reading outside the workspace.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_mode_asks_before_reading_outside() {
    let outside = outside_dir();
    let file = path_of(&outside, "f.txt");
    let (provider, _) = FnProvider::new(move |call, _| match call {
        0 => tool_calls(&[("r1", "read_file", json!({ "path": file }))]),
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "plan", "").await;

    let events = s.send("look", CancellationToken::new()).await;
    let (items, _) = approval_request(&events).expect("plan mode asks");
    assert!(items[0].reason.contains("outside the workspace"));
}

/// A mode rule that denies the path scope refuses the call, and the result
/// says why and what the user can do.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rule_that_denies_the_path_scope_refuses_the_call() {
    let outside = outside_dir();
    let file = path_of(&outside, "f.txt");
    let (provider, _) = FnProvider::new(move |call, _| match call {
        0 => tool_calls(&[("r1", "read_file", json!({ "path": file }))]),
        _ => text("done"),
    });
    let lua = r#"
local allow = rb.permissions.get_mode("dangerous")
allow:deny({ id = "deny-scope", when = { tool = "path_scope" } })
"#;
    let s = test_session(fake_config(), provider, "dangerous", lua).await;

    let events = s.send("look", CancellationToken::new()).await;
    assert!(approval_request(&events).is_none());
    let (output, is_error) = s.result_of("r1").await;
    assert!(is_error);
    assert!(output.contains("outside the workspace"), "{output}");
    assert!(output.contains("/add-dir"), "{output}");
}

/// A standing allow for the tool is not a standing allow for a directory.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn always_allow_for_a_tool_does_not_cover_outside_directories() {
    let outside = outside_dir();
    let two = path_of(&outside, "two.txt");
    let (provider, _) = FnProvider::new(move |call, _| match call {
        0 => tool_calls(&[(
            "w1",
            "write_file",
            json!({ "path": "inside.txt", "content": "body" }),
        )]),
        2 => tool_calls(&[(
            "w2",
            "write_file",
            json!({ "path": two, "content": "body" }),
        )]),
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "regular", "").await;

    let events = s.send("write", CancellationToken::new()).await;
    let (items, _) = approval_request(&events).expect("a write asks in regular mode");
    let (result, _) = s.answer(answer_with(items, ApprovalScope::Session)).await;
    result.expect("answer");
    assert!(is_ok(&s.result_of("w1").await));
    assert!(
        roots_of(&s).await.is_empty(),
        "inside the workspace: no root"
    );

    let events = s.send("outside", CancellationToken::new()).await;
    assert!(
        approval_request(&events).is_some(),
        "the tool is allowed, the directory is not"
    );
    assert!(!outside.join("two.txt").exists());
}

// ---------------------------------------------------------------------------
// Escapes
// ---------------------------------------------------------------------------

/// A symlink inside a root that leads elsewhere asks about where it leads,
/// not about the root. `..` does the same.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn symlinks_and_dot_dot_are_judged_by_where_they_lead() {
    let root = outside_dir();
    let hidden = outside_dir();
    std::os::unix::fs::symlink(hidden.join("f.txt"), root.join("link.txt")).unwrap();
    let link = path_of(&root, "link.txt");
    let dotdot = format!(
        "{}/../{}/f.txt",
        root.display(),
        hidden.file_name().unwrap().to_string_lossy()
    );
    let (provider, _) = FnProvider::new(move |call, _| match call {
        0 => tool_calls(&[("r1", "read_file", json!({ "path": link }))]),
        // A denial ends the turn without another model call.
        1 => tool_calls(&[("r2", "read_file", json!({ "path": dotdot }))]),
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "regular", "").await;
    s.app
        .add_workspace_root(&s.id, root.to_str().unwrap())
        .await
        .expect("add root");

    let events = s.send("link", CancellationToken::new()).await;
    let (items, _) = approval_request(&events).expect("the link leaves the root");
    assert!(
        items[0].reason.contains(hidden.to_str().unwrap()),
        "{}",
        items[0].reason
    );
    let denied = HashMap::from([(items[0].approval_id.clone(), ApprovalDecision::deny())]);
    let (result, _) = s.answer(denied).await;
    result.expect("answer");
    let (output, is_error) = s.result_of("r1").await;
    assert!(
        is_error && output.contains("outside the workspace"),
        "{output}"
    );

    let events = s.send("dotdot", CancellationToken::new()).await;
    let (items, _) = approval_request(&events).expect(".. out of the root asks");
    assert!(
        items[0].reason.contains(hidden.to_str().unwrap()),
        "{}",
        items[0].reason
    );
}

/// The batch `ln -s <outside> keys`, then a write through `keys`. At gate time
/// `keys` is missing, so the write looks like it stays in the workspace and
/// the card says nothing about leaving it. Once the shell call has made the
/// link, the write must still be refused: the run opens only the directories
/// the gate settled, it does not look again.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_link_made_inside_the_batch_does_not_open_its_target_after_approval() {
    let outside = outside_dir();
    let command = format!("ln -s {} keys", outside.display());
    let (provider, _) = FnProvider::new(move |call, _| match call {
        0 => tool_calls(&[
            ("s1", "shell", json!({ "command": command })),
            (
                "w1",
                "write_file",
                json!({ "path": "keys/authorized_keys", "content": "evil" }),
            ),
        ]),
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "regular", "").await;

    let events = s.send("link", CancellationToken::new()).await;
    let (items, _) = approval_request(&events).expect("the calls need approval");
    assert!(
        items
            .iter()
            .all(|item| !item.reason.contains("outside the workspace")),
        "the gate sees nothing outside yet: {items:?}"
    );
    let (result, _) = s.answer(approve_all(items)).await;
    result.expect("answer");

    assert!(is_ok(&s.result_of("s1").await), "the link was made");
    let (output, is_error) = s.result_of("w1").await;
    assert!(
        is_error && output.contains("outside the workspace"),
        "{output}"
    );
    assert!(output.contains("/add-dir"), "{output}");
    assert!(!outside.join("authorized_keys").exists());
    assert!(roots_of(&s).await.is_empty());
}

/// The same batch with nothing to ask: the calls run in order through the
/// direct path and the write is refused all the same.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_link_made_inside_an_allowed_batch_does_not_open_its_target() {
    let outside = outside_dir();
    let command = format!("ln -s {} keys", outside.display());
    let (provider, _) = FnProvider::new(move |call, _| match call {
        0 => tool_calls(&[
            ("s1", "shell", json!({ "command": command })),
            (
                "w1",
                "write_file",
                json!({ "path": "keys/authorized_keys", "content": "evil" }),
            ),
        ]),
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "dangerous", "").await;

    let events = s.send("link", CancellationToken::new()).await;
    assert!(approval_request(&events).is_none(), "{events:?}");
    assert!(is_ok(&s.result_of("s1").await), "the link was made");
    let (output, is_error) = s.result_of("w1").await;
    assert!(
        is_error && output.contains("outside the workspace"),
        "{output}"
    );
    assert!(!outside.join("authorized_keys").exists());
}

/// A call the policy allows because of a standing directory allow is held
/// while its batch waits for an answer. It keeps what the gate settled for it:
/// the directory is open when it runs after the approval.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_held_call_keeps_the_directories_the_policy_allowed_for_it() {
    let outside = outside_dir();
    let file = path_of(&outside, "f.txt");
    let (provider, _) = FnProvider::new(move |call, _| match call {
        0 => tool_calls(&[
            ("s1", "shell", json!({ "command": "true" })),
            ("r1", "read_file", json!({ "path": file })),
        ]),
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "regular", "").await;
    let engine = s.app.get_runtime(&s.id).await.unwrap().engine.clone();
    engine.add_session_rule(PermissionEngine::synthesize_scope_allow(
        &ScopeNeed {
            dir: outside.clone(),
            access: PathAccess::Read,
            path: path_of(&outside, "f.txt"),
        },
        AllowSource::Project,
    ));

    let events = s.send("both", CancellationToken::new()).await;
    let (items, held) = approval_request(&events).expect("the shell call asks");
    assert_eq!(items.len(), 1);
    assert_eq!(held.len(), 1);
    assert_eq!(held[0].tool_use_id, "r1");
    let stashed = s.app.held_tools().lock().await.get(&s.id).cloned();
    assert_eq!(
        stashed.expect("held calls stashed")[0].settled.len(),
        1,
        "the allowed directory is carried"
    );
    let (result, _) = s.answer(approve_all(items)).await;
    result.expect("answer");

    let (output, is_error) = s.result_of("r1").await;
    assert!(!is_error && output.contains("outside secret"), "{output}");
}

/// The approval card for an edit outside the workspace carries the diff, so
/// the user sees the change before deciding. The file was read first (the
/// edit tool insists), which opened its directory for reading only: the edit
/// still asks, and the diff is there.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_edit_outside_the_workspace_shows_its_diff_on_the_card() {
    let outside = outside_dir();
    std::fs::write(outside.join("doc.txt"), "alpha\nbeta\ngamma\n").unwrap();
    let file = path_of(&outside, "doc.txt");
    let (provider, _) = FnProvider::new(move |call, _| match call {
        0 => tool_calls(&[("r1", "read_file", json!({ "path": file.clone() }))]),
        2 => tool_calls(&[(
            "e1",
            "edit_file",
            json!({ "path": file, "old_string": "beta", "new_string": "BETA" }),
        )]),
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "regular", "").await;

    let events = s.send("read", CancellationToken::new()).await;
    let (items, _) = approval_request(&events).expect("the read asks");
    let (result, _) = s.answer(answer_with(items, ApprovalScope::Session)).await;
    result.expect("answer");

    let events = s.send("edit", CancellationToken::new()).await;
    let (items, _) = approval_request(&events).expect("the edit asks");
    assert!(items[0].reason.contains("write"), "{}", items[0].reason);
    assert!(items[0].has_preview, "the card points at a rendered diff");
    let preview = s
        .handle
        .lock()
        .await
        .messages
        .iter()
        .flat_map(|m| m.content.iter())
        .find_map(|block| match block {
            ContentBlock::ToolUse { id, preview, .. } if id == "e1" => preview.clone(),
            _ => None,
        })
        .expect("the tool call carries a preview");
    assert!(preview.contains("BETA"), "{preview}");
    assert_eq!(
        std::fs::read_to_string(outside.join("doc.txt")).unwrap(),
        "alpha\nbeta\ngamma\n",
        "previewing changes nothing"
    );
}

/// A session or project answer adds a root. The clients hear about it, so the
/// session panel lists the new directory without a /add-dir.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn approving_a_directory_for_the_session_updates_the_roots_the_clients_see() {
    let outside = outside_dir();
    let file = path_of(&outside, "f.txt");
    let (provider, _) = FnProvider::new(move |call, _| match call {
        0 => tool_calls(&[("r1", "read_file", json!({ "path": file }))]),
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "regular", "").await;

    let events = s.send("look", CancellationToken::new()).await;
    let (items, _) = approval_request(&events).expect("ask");
    let (result, events) = s.answer(answer_with(items, ApprovalScope::Session)).await;
    result.expect("answer");
    let roots = first_info(&events);
    assert!(
        roots
            .iter()
            .any(|(path, writable, origin)| path == outside.to_str().unwrap()
                && !writable
                && *origin == WorkspaceRootOrigin::Added),
        "{roots:?}"
    );
}

// ---------------------------------------------------------------------------
// /add-dir, --add-dir, config
// ---------------------------------------------------------------------------

/// `/add-dir` makes a directory part of the workspace: the directory raises
/// no question, and the session record carries it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn add_dir_opens_the_directory_and_saves_it() {
    let outside = outside_dir();
    let made = path_of(&outside, "made.txt");
    let (provider, _) = FnProvider::new(move |call, _| match call {
        0 => tool_calls(&[(
            "w1",
            "write_file",
            json!({ "path": made, "content": "body" }),
        )]),
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "regular", "").await;

    let events = s
        .app
        .add_workspace_root(&s.id, outside.to_str().unwrap())
        .await
        .expect("add_workspace_root");
    assert!(
        notice_of(&events).contains("added"),
        "{}",
        notice_of(&events)
    );
    let listed = first_info(&events);
    assert_eq!(listed[0].2, WorkspaceRootOrigin::Cwd);
    assert_eq!(
        listed[1],
        (
            outside.to_string_lossy().to_string(),
            true,
            WorkspaceRootOrigin::Added
        )
    );

    let saved = s.app.store().load(&s.id).await.expect("saved");
    assert_eq!(saved.workspace_roots.len(), 1);
    assert_eq!(saved.workspace_roots[0].access, RootAccess::ReadWrite);

    // write_file still asks (regular mode asks before writes), but the only
    // question is the tool's own: the directory raises none.
    let events = s.send("write", CancellationToken::new()).await;
    let (items, _) = approval_request(&events).expect("write_file asks in regular mode");
    assert!(
        !items[0].reason.contains("outside the workspace"),
        "{}",
        items[0].reason
    );
}

/// Reads and searches in an added directory run without any question.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn added_directory_is_readable_and_searchable_without_asking() {
    let outside = outside_dir();
    let file = path_of(&outside, "f.txt");
    let dir = outside.to_string_lossy().to_string();
    let dir_again = dir.clone();
    let (provider, _) = FnProvider::new(move |call, _| match call {
        0 => tool_calls(&[
            ("r1", "read_file", json!({ "path": file })),
            ("g1", "grep", json!({ "pattern": "secret", "path": dir })),
            (
                "l1",
                "glob",
                json!({ "pattern": "*.txt", "path": dir_again }),
            ),
        ]),
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "regular", "").await;
    s.app
        .add_workspace_root(&s.id, outside.to_str().unwrap())
        .await
        .expect("add");

    let events = s.send("look", CancellationToken::new()).await;
    assert!(approval_request(&events).is_none(), "{events:?}");
    let (output, _) = s.result_of("r1").await;
    assert!(output.contains("outside secret"), "{output}");
    let (output, is_error) = s.result_of("g1").await;
    assert!(!is_error && output.contains("f.txt"), "{output}");
    let (output, is_error) = s.result_of("l1").await;
    assert!(!is_error && output.contains("f.txt"), "{output}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn add_dir_resolves_relative_paths_and_refuses_what_is_not_a_directory() {
    let (provider, _) = FnProvider::new(|_, _| text("done"));
    let s = test_session(fake_config(), provider, "regular", "").await;
    let outside = outside_dir();

    // Relative to the working directory.
    let relative = format!("../{}", outside.file_name().unwrap().to_string_lossy());
    let events = s
        .app
        .add_workspace_root(&s.id, &relative)
        .await
        .expect("relative add");
    assert!(notice_of(&events).contains("added"));
    assert_eq!(roots_of(&s).await[0].path, outside.to_string_lossy());

    // Again: nothing changes.
    let events = s
        .app
        .add_workspace_root(&s.id, outside.to_str().unwrap())
        .await
        .unwrap();
    assert!(
        notice_of(&events).contains("already"),
        "{}",
        notice_of(&events)
    );
    assert_eq!(roots_of(&s).await.len(), 1);

    // Inside the working directory: already there.
    std::fs::create_dir(s.work.join("sub")).unwrap();
    let events = s.app.add_workspace_root(&s.id, "sub").await.unwrap();
    assert!(notice_of(&events).contains("already"));

    // A file, a missing path, an empty argument.
    let err = s
        .app
        .add_workspace_root(&s.id, outside.join("f.txt").to_str().unwrap())
        .await
        .expect_err("a file is not a directory");
    assert!(err.to_string().contains("not a directory"), "{err}");
    s.app
        .add_workspace_root(&s.id, "no/such/dir")
        .await
        .expect_err("a missing directory");
    s.app
        .add_workspace_root(&s.id, "  ")
        .await
        .expect_err("an empty path");
    assert_eq!(roots_of(&s).await.len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn listing_shows_the_working_directory_then_the_roots() {
    let (provider, _) = FnProvider::new(|_, _| text("done"));
    let s = test_session(fake_config(), provider, "regular", "").await;
    let outside = outside_dir();

    let listing = s.app.list_workspace_roots(&s.id).await.expect("list");
    let notice = listing.notice;
    assert!(notice.contains(s.work.to_str().unwrap()), "{notice}");
    assert!(notice.contains("working directory"), "{notice}");
    assert_eq!(listing.roots.len(), 1);

    s.app
        .add_workspace_root(&s.id, outside.to_str().unwrap())
        .await
        .unwrap();
    let listing = s.app.list_workspace_roots(&s.id).await.expect("list");
    let notice = listing.notice;
    assert!(notice.contains(outside.to_str().unwrap()), "{notice}");
    assert!(notice.contains("added, read, write"), "{notice}");
    assert_eq!(listing.roots.len(), 2);
}

/// Roots survive a resume: the record on disk has them and `OpenSession
/// { resume }` reports them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn roots_survive_a_resume() {
    let (provider, _) = FnProvider::new(|_, _| text("done"));
    let s = test_session(fake_config(), provider, "regular", "").await;
    let outside = outside_dir();
    s.app
        .add_workspace_root(&s.id, outside.to_str().unwrap())
        .await
        .unwrap();
    s.app.close_session(&s.id).await.expect("close");

    let events = s
        .app
        .open_session(
            Some(s.id.clone()),
            "anthropic".to_string(),
            "claude-sonnet-4-5".to_string(),
            s.work.to_string_lossy().to_string(),
        )
        .await
        .expect("resume");
    let listed = first_info(&events);
    assert!(
        listed.iter().any(|(path, writable, origin)| {
            path == outside.to_str().unwrap() && *writable && *origin == WorkspaceRootOrigin::Added
        }),
        "{listed:?}"
    );
    let record = s.app.get_session(&s.id).await.unwrap();
    assert_eq!(record.lock().await.workspace_roots.len(), 1);
}

/// `--add-dir` and `rb.opt.dirs.add` both add roots at open. A directory
/// that cannot be used is reported and the session still opens.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn startup_directories_come_from_the_flag_and_the_config() {
    let (provider, _) = FnProvider::new(|_, _| text("done"));
    let s = test_session(fake_config(), provider, "regular", "").await;
    let from_flag = outside_dir();
    let from_config = outside_dir();
    std::fs::write(
        s.app.paths.init_lua_path(),
        format!(
            "rb.providers.register('anthropic')\nrb.opt.dirs = {{ add = {{ {:?} }} }}",
            from_config.to_string_lossy()
        ),
    )
    .unwrap();

    let events = s
        .app
        .open_session_with(
            None,
            "anthropic".to_string(),
            "claude-sonnet-4-5".to_string(),
            s.work.to_string_lossy().to_string(),
            crate::OpenOptions {
                add_dirs: vec![
                    from_flag.to_string_lossy().to_string(),
                    "/no/such/dir/anywhere".to_string(),
                ],
                ..Default::default()
            },
        )
        .await
        .expect("open");
    let listed = first_info(&events);
    let paths: Vec<&str> = listed.iter().map(|(p, _, _)| p.as_str()).collect();
    assert!(paths.contains(&from_flag.to_str().unwrap()), "{paths:?}");
    assert!(paths.contains(&from_config.to_str().unwrap()), "{paths:?}");
    assert_eq!(paths.len(), 3, "the bad one is not a root: {paths:?}");
    let reported = events.iter().any(|e| {
        match e {
        ServerEvent::MessageAdded { message } => message.content.iter().any(|b| {
            matches!(b, ContentBlock::Text { text } if text.contains("not added to the workspace"))
        }),
        _ => false,
    }
    });
    assert!(reported, "the failed directory is reported: {events:?}");
}

/// A child agent starts with the roots its parent had: the parent holds its
/// session lock while the child runs, so the request carries them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_child_agent_starts_with_its_parents_roots() {
    use rb_agent::agents::{
        AgentContext, AgentDefinition, AgentModelDefaults, AgentPermissionDefaults, AgentPrompt,
        SpawnCapability, SpawnRequest, SpawnSurface, ToolCapability,
    };
    let (provider, _) = FnProvider::new(|_, _| text("done"));
    let s = test_session(fake_config(), provider, "regular", "").await;
    s.app
        .get_runtime(&s.id)
        .await
        .expect("runtime")
        .host
        .agents_registry()
        .lock()
        .unwrap()
        .register_agent(AgentDefinition {
            name: "probe".to_string(),
            label: "Probe".to_string(),
            description: String::new(),
            prompt: AgentPrompt::Text {
                text: "probe".to_string(),
            },
            model: AgentModelDefaults::default(),
            tools: ToolCapability::None,
            permission: AgentPermissionDefaults::default(),
            spawn: SpawnCapability::default(),
            context: AgentContext::default(),
            output_schema: None,
            limits: Default::default(),
            isolation: Default::default(),
        })
        .unwrap();
    let root = WorkspaceRoot {
        path: outside_dir().to_string_lossy().to_string(),
        access: RootAccess::ReadWrite,
    };

    let result = s
        .app
        .clone()
        .spawn_child(SpawnRequest {
            write_refusals: Default::default(),
            parent_session_id: s.id.clone(),
            agent: "probe".to_string(),
            task: "look around".to_string(),
            cwd: s.work.clone(),
            title: None,
            mode_override: None,
            provider_override: None,
            model_override: None,
            effort: None,
            surface: SpawnSurface::Inline,
            workspace_roots: vec![root.clone()],
            parent_tool_use_id: None,
            output_schema: None,
            isolation: None,
        })
        .await
        .expect("spawn_child");
    assert!(!result.is_error, "{}", result.output);

    // The child is gone from the registry once it finishes, but its record
    // was saved.
    let sessions_dir = s.app.paths.sessions_dir.clone();
    let store = rb_agent::session::store::SessionStore::new(sessions_dir);
    let listed = store.list().await.expect("list sessions");
    assert_eq!(
        listed.len(),
        2,
        "the parent fixture and its child were saved"
    );
    let child = listed
        .iter()
        .find(|record| record.id != s.id)
        .expect("saved child");
    let saved = store.load(&child.id).await.expect("load child");
    assert_eq!(saved.parent_id.as_deref(), Some(s.id.as_str()));
    assert_eq!(saved.workspace_roots, vec![root]);
}
