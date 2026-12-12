//! File snapshots around a session's turns: that the engine takes them,
//! that `ListTurns` counts what a rewind would touch, and that a rewind's
//! three restore modes do what they say to the workspace files. The shadow
//! git layer itself is `rb_tools::snapshots` and has its own tests.

use super::*;
use crate::testing::{FnProvider, TestSession, test_session, text, tool_calls};
use rb_ipc::SnapshotRestore;
use serde_json::json;
use std::path::Path;

/// A session that answers every turn in text, whose workspace is the test's
/// own scratch directory.
async fn session(lua: &str) -> TestSession {
    let (provider, _) = FnProvider::new(|n, _| text(&format!("reply {n}")));
    test_session(fake_config(), provider, "regular", lua).await
}

async fn turns(app: &Arc<Engine>, id: &str) -> (u64, Vec<rb_ipc::TurnInfo>) {
    match app.list_turns(id).await.unwrap().remove(0) {
        ServerEvent::TurnList {
            revision, turns, ..
        } => (revision, turns),
        other => panic!("expected TurnList, got {other:?}"),
    }
}

/// Run a user turn the way the daemon does, through the turn runner: the
/// pre-turn snapshot runs in the turn itself, the end-of-turn one in the
/// runner, once the turn is over.
async fn send(s: &TestSession, message: &str) {
    let runner = TurnRunner::new(s.app.clone());
    let cancel = runner.claim(&s.id).await.expect("claim the turn slot");
    let bus = s.app.get_bus(&s.id).await.expect("the session's bus");
    runner
        .run(
            s.id.clone(),
            bus,
            cancel,
            TurnWork::Message(vec![ContentBlock::Text {
                text: message.to_string(),
            }]),
        )
        .await;
}

/// Rewind as a client does, attached, and say what the daemon told its
/// clients: how many messages went, what happened to the files, and the
/// notice, if any.
async fn rewound(
    app: &Arc<Engine>,
    s: &TestSession,
    message_id: &str,
    revision: u64,
    restore: SnapshotRestore,
) -> (usize, Option<rb_ipc::CodeRestore>, Option<String>) {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    app.attach_writer(&s.id, tx).await.expect("attach");
    let events = app
        .clone()
        .rewind_session(&s.id, message_id, revision, restore)
        .await
        .unwrap();
    let mut seen = None;
    // A rewind that happened is broadcast on the bus; one the daemon refused
    // comes back in the reply. Both are looked at, and the last one wins.
    for event in events {
        if let ServerEvent::SessionRewound {
            removed_messages,
            code,
            notice,
            ..
        } = event
        {
            seen = Some((removed_messages, code, notice));
        }
    }
    while let Ok(message) = rx.try_recv() {
        for event in message.to_server_events() {
            if let ServerEvent::SessionRewound {
                removed_messages,
                code,
                notice,
                ..
            } = event
            {
                seen = Some((removed_messages, code, notice));
            }
        }
    }
    seen.unwrap_or_else(|| panic!("no SessionRewound for {message_id}"))
}

fn read(path: &std::path::Path) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

/// `/redo` as a client does, attached, and say what the daemon told its
/// clients, as [`rewound`] does.
async fn redo(
    app: &Arc<Engine>,
    s: &TestSession,
) -> (usize, Option<rb_ipc::CodeRestore>, Option<String>) {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    app.attach_writer(&s.id, tx).await.expect("attach");
    let events = app.clone().redo_restore(&s.id).await.unwrap();
    let mut seen = None;
    for event in events.into_iter().chain(drain_events(&mut rx)) {
        if let ServerEvent::SessionRewound {
            removed_messages,
            code,
            notice,
            ..
        } = event
        {
            seen = Some((removed_messages, code, notice));
        }
    }
    seen.unwrap_or_else(|| panic!("no SessionRewound for redo of {}", s.id))
}

fn drain_events(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<std::sync::Arc<rb_ipc::ServerMessage>>,
) -> Vec<ServerEvent> {
    let mut events = Vec::new();
    while let Ok(message) = rx.try_recv() {
        events.extend(message.to_server_events());
    }
    events
}

/// Two turns, the second of which changes files through a tool, as a real
/// turn does: `a.txt` rewritten and `b.txt` added by the model. Snapshots
/// bracket each turn, so a rewind to before turn 2 undoes its files. The
/// harness leaves snapshots off, so the workspace turns them on.
const ON: &str = "rb.opt.snapshots = { enabled = true }";

async fn two_turn_workspace() -> TestSession {
    let (provider, _) = FnProvider::new(|call, _| match call {
        0 => text("nothing yet"),
        1 => tool_calls(&[(
            "call-shell",
            "shell",
            json!({ "command": "printf 'two\\n' > a.txt; printf 'new\\n' > b.txt" }),
        )]),
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "dangerous", ON).await;
    std::fs::write(s.work.join("a.txt"), "one\n").expect("seed a");
    send(&s, "turn 1").await;
    send(&s, "turn 2").await;
    assert_eq!(read(&s.work.join("a.txt")), "two\n");
    s
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_picker_counts_the_files_a_rewind_would_touch() {
    let s = two_turn_workspace().await;
    let (_, listed) = turns(&s.app, &s.id).await;
    assert_eq!(listed.len(), 2);
    // Turn 2 rewrote a.txt and added b.txt: rewinding to before either turn
    // touches both files.
    assert_eq!(listed[0].files_changed, 2, "{listed:?}");
    assert_eq!(listed[1].files_changed, 2, "{listed:?}");
    assert_eq!(
        listed[1].snapshot_paths.as_ref().unwrap(),
        &["a.txt", "b.txt"]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rewind_that_restores_the_code_puts_the_workspace_back() {
    let s = two_turn_workspace().await;
    let (revision, listed) = turns(&s.app, &s.id).await;

    let (removed, code, notice) = rewound(
        &s.app,
        &s,
        &listed[1].message_id,
        revision,
        SnapshotRestore::Both,
    )
    .await;
    assert_eq!(
        removed, 4,
        "the turn, its tool round and its answer are cut"
    );
    assert!(notice.is_none(), "{notice:?}");
    let code = code.expect("the files were restored");

    assert_eq!(code.restored, ["a.txt"], "{code:?}");
    assert_eq!(code.removed, ["b.txt"], "{code:?}");
    assert!(code.skipped.is_empty(), "{code:?}");
    assert_eq!(read(&s.work.join("a.txt")), "one\n");
    assert!(!s.work.join("b.txt").exists());
    // The conversation went back with the files.
    let live = s.handle.lock().await;
    let prompts: Vec<&String> = live
        .messages
        .iter()
        .filter(|m| m.role == Role::User)
        .filter_map(|m| {
            m.content.iter().find_map(|b| match b {
                ContentBlock::Text { text } => Some(text),
                _ => None,
            })
        })
        .collect();
    assert_eq!(prompts, ["turn 1"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_code_rewind_restores_the_files_and_keeps_the_conversation() {
    let s = two_turn_workspace().await;
    let (revision, listed) = turns(&s.app, &s.id).await;
    let before = s.handle.lock().await.messages.len();

    let (removed, code, _) = rewound(
        &s.app,
        &s,
        &listed[1].message_id,
        revision,
        SnapshotRestore::Code,
    )
    .await;

    assert_eq!(removed, 0, "nothing is cut");
    let code = code.expect("the files were restored");
    assert_eq!(code.restored, ["a.txt"], "{code:?}");
    assert_eq!(code.removed, ["b.txt"], "{code:?}");
    assert_eq!(read(&s.work.join("a.txt")), "one\n");
    assert!(!s.work.join("b.txt").exists());
    assert_eq!(s.handle.lock().await.messages.len(), before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_conversation_rewind_leaves_the_files_alone() {
    let s = two_turn_workspace().await;
    let (revision, listed) = turns(&s.app, &s.id).await;

    let (_, code, _) = rewound(
        &s.app,
        &s,
        &listed[1].message_id,
        revision,
        SnapshotRestore::Conversation,
    )
    .await;

    assert!(code.is_none());
    assert_eq!(read(&s.work.join("a.txt")), "two\n");
    assert!(s.work.join("b.txt").exists());
}

/// A turn that changes files through a tool is snapshotted the same way:
/// the end-of-turn snapshot holds what the turn did.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn files_a_turn_changed_through_a_tool_come_back() {
    let (provider, _) = FnProvider::new(|call, _| match call {
        0 => tool_calls(&[(
            "call-write",
            "write_file",
            json!({ "path": "made.txt", "content": "made by the model\n" }),
        )]),
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "dangerous", ON).await;
    send(&s, "make a file").await;
    assert_eq!(read(&s.work.join("made.txt")), "made by the model\n");

    let (revision, listed) = turns(&s.app, &s.id).await;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].files_changed, 1, "{listed:?}");

    let (_, code, _) = rewound(
        &s.app,
        &s,
        &listed[0].message_id,
        revision,
        SnapshotRestore::Both,
    )
    .await;
    let code = code.expect("the files were restored");
    assert_eq!(code.removed, ["made.txt"], "{code:?}");
    assert!(!s.work.join("made.txt").exists());
}

/// A workspace the store refuses (here: over the file limit) is said so in
/// the transcript once, and its rewinds cut the conversation only.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_workspace_says_so_once_and_rewinds_the_conversation_only() {
    let s = session("rb.opt.snapshots = { enabled = true, max_files = 1 }").await;
    std::fs::write(s.work.join("a.txt"), "one\n").expect("write a");
    std::fs::write(s.work.join("b.txt"), "two\n").expect("write b");
    send(&s, "turn 1").await;
    std::fs::write(s.work.join("a.txt"), "changed\n").expect("rewrite a");
    send(&s, "turn 2").await;

    // One notice, after the first refusal.
    let notices = s
        .handle
        .lock()
        .await
        .messages
        .iter()
        .filter(|m| m.role == Role::System)
        .filter_map(|m| {
            m.content.iter().find_map(|b| match b {
                ContentBlock::Text { text } => Some(text.as_str()),
                _ => None,
            })
        })
        .filter(|t| t.contains("file snapshots of this workspace stopped"))
        .count();
    assert_eq!(notices, 1);

    let (revision, listed) = turns(&s.app, &s.id).await;
    assert_eq!(listed[0].files_changed, 0, "{listed:?}");
    let (removed, code, notice) = rewound(
        &s.app,
        &s,
        &listed[1].message_id,
        revision,
        SnapshotRestore::Both,
    )
    .await;
    // The conversation was still cut; the notice says the files stayed.
    assert_eq!(removed, 2);
    assert!(code.is_none());
    let notice = notice.expect("the rewind says the files stayed");
    assert!(notice.contains("files were not restored"), "{notice}");
    assert_eq!(read(&s.work.join("a.txt")), "changed\n");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn snapshots_can_be_turned_off() {
    let s = session("rb.opt.snapshots = { enabled = false }").await;
    std::fs::write(s.work.join("a.txt"), "one\n").expect("write a");
    send(&s, "turn 1").await;
    std::fs::write(s.work.join("a.txt"), "changed\n").expect("rewrite a");
    send(&s, "turn 2").await;

    let (revision, listed) = turns(&s.app, &s.id).await;
    assert_eq!(listed[0].files_changed, 0, "{listed:?}");
    // No shadow repository was made.
    let snapshots = s.app.paths_for_test().data_dir.join("snapshots");
    let made = std::fs::read_dir(&snapshots)
        .map(|entries| entries.filter_map(|e| e.ok()).count())
        .unwrap_or(0);
    assert_eq!(made, 0);

    let (_, code, _) = rewound(
        &s.app,
        &s,
        &listed[1].message_id,
        revision,
        SnapshotRestore::Both,
    )
    .await;
    assert!(code.is_none());
    assert_eq!(read(&s.work.join("a.txt")), "changed\n");
}

/// The session's ref drops with the session, so a deleted session's trees
/// collect.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deleting_a_session_drops_its_snapshot_ref() {
    let s = two_turn_workspace().await;
    let ref_file = |app: &Arc<Engine>, id: &str| {
        let root = app.paths_for_test().data_dir.join("snapshots");
        std::fs::read_dir(&root)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.path().join("refs").join("rb").join(id))
            .find(|path| path.exists())
    };
    assert!(ref_file(&s.app, &s.id).is_some(), "the ref exists");
    s.app.delete_session(&s.id).await.unwrap();
    assert!(ref_file(&s.app, &s.id).is_none(), "the ref is gone");
}

/// A rewind of a workspace the session never snapshotted (an old session,
/// opened again) says the files were not restored instead of failing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rewind_without_snapshots_says_the_files_stayed() {
    let s = session("rb.opt.snapshots = { enabled = false }").await;
    send(&s, "turn 1").await;
    send(&s, "turn 2").await;
    let (revision, listed) = turns(&s.app, &s.id).await;

    let (_, code, notice) = rewound(
        &s.app,
        &s,
        &listed[1].message_id,
        revision,
        SnapshotRestore::Both,
    )
    .await;
    assert!(code.is_none());
    let notice = notice.expect("the rewind says the files stayed");
    assert!(notice.contains("files were not restored"), "{notice}");
}

/// Every refusal is checked before any file is touched, in both restore
/// modes: a picker the session left behind (a stale revision) or a turn the
/// session never had must not restore files, or a second client's edits
/// would be written back by a rewind that then cuts nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stale_rewind_restores_no_files() {
    for mode in [SnapshotRestore::Both, SnapshotRestore::Code] {
        let s = two_turn_workspace().await;
        let (revision, listed) = turns(&s.app, &s.id).await;
        let reply = s
            .app
            .rewind_session(&s.id, &listed[1].message_id, revision + 1, mode)
            .await
            .unwrap();
        assert!(
            matches!(
                reply.as_slice(),
                [ServerEvent::HistoryRefused {
                    reason: rb_ipc::HistoryRefusal::StaleRevision,
                    ..
                }]
            ),
            "a stale revision is refused before the files: {reply:?}"
        );
        assert_eq!(read(&s.work.join("a.txt")), "two\n");
        assert!(s.work.join("b.txt").exists(), "nothing was removed");
    }
}

/// A turn the session never had is refused the same way, before any file is
/// touched.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rewind_of_an_unknown_turn_touches_no_files() {
    let s = two_turn_workspace().await;
    let (revision, _) = turns(&s.app, &s.id).await;
    let reply = s
        .app
        .rewind_session(&s.id, "no-such-turn", revision, SnapshotRestore::Both)
        .await
        .unwrap();
    assert!(
        matches!(
            reply.as_slice(),
            [ServerEvent::HistoryRefused {
                reason: rb_ipc::HistoryRefusal::UnknownTurn,
                ..
            }]
        ),
        "an unknown turn is refused before the files: {reply:?}"
    );
    assert_eq!(read(&s.work.join("a.txt")), "two\n");
    assert!(s.work.join("b.txt").exists(), "nothing was removed");
}

/// A second session open in `work`, with a runtime so the work it holds
/// counts, and its id.
async fn other_session_in(app: &Arc<Engine>, work: &Path) -> String {
    let record = SessionRecord::new("anthropic", "claude-sonnet-4-5", &work.to_string_lossy());
    let other = record.id.clone();
    app.store().save(&record).await.expect("persist");
    app.insert_session_for_test(record).await;
    let init = app.paths_for_test().data_dir.join("b-init.lua");
    std::fs::write(&init, "").expect("write init");
    let runtime = SessionRuntime::with_hooks(
        &init,
        None,
        |_, _| Vec::new(),
        app.exec_for_test(),
        crate::testing::bundled_session_plugins(app.paths_for_test().skill_roots()),
    )
    .expect("runtime");
    runtime.set_mode("regular".into()).await;
    app.insert_runtime_for_test(&other, Arc::new(runtime)).await;
    other
}

/// A code restore waits for every other session working in the workspace:
/// restoring files under another session's running turn would race it, and
/// the refusal names the session so the user knows what to stop.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_code_restore_waits_for_another_session_in_the_workspace() {
    let s = two_turn_workspace().await;
    let (revision, listed) = turns(&s.app, &s.id).await;
    let other = other_session_in(&s.app, &s.work).await;
    let held = TurnRunner::new(s.app.clone())
        .claim(&other)
        .await
        .expect("claim the other session's turn");

    let app = s.app.clone();
    for mode in [SnapshotRestore::Both, SnapshotRestore::Code] {
        let reply = app
            .clone()
            .rewind_session(&s.id, &listed[1].message_id, revision, mode)
            .await
            .unwrap();
        match reply.as_slice() {
            [
                ServerEvent::HistoryRefused {
                    reason: rb_ipc::HistoryRefusal::WorkRunning,
                    message,
                    ..
                },
            ] => assert!(message.contains(&other), "names the session: {message}"),
            other => panic!("expected a refusal naming the other session: {other:?}"),
        }
    }
    assert_eq!(read(&s.work.join("a.txt")), "two\n");
    assert!(s.work.join("b.txt").exists(), "nothing was restored");

    // The other session's turn over, the rewind goes through.
    held.token().cancel();
    drop(held);
    let (removed, code, _) = rewound(
        &s.app,
        &s,
        &listed[1].message_id,
        revision,
        SnapshotRestore::Both,
    )
    .await;
    assert_eq!(removed, 4);
    code.expect("the files were restored once the workspace was idle");
    assert_eq!(read(&s.work.join("a.txt")), "one\n");
    assert!(!s.work.join("b.txt").exists());
}

/// A session working *under* the workspace races the same files through
/// its own shadow repo, and nothing serializes the two: a restore of the
/// parent waits for it too.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_code_restore_waits_for_a_session_under_the_workspace() {
    let s = two_turn_workspace().await;
    let (revision, listed) = turns(&s.app, &s.id).await;
    let sub = s.work.join("app");
    std::fs::create_dir_all(&sub).expect("make the subdirectory");
    let other = other_session_in(&s.app, &sub).await;
    let held = TurnRunner::new(s.app.clone())
        .claim(&other)
        .await
        .expect("claim the subdirectory session's turn");

    let reply = s
        .app
        .clone()
        .rewind_session(
            &s.id,
            &listed[1].message_id,
            revision,
            SnapshotRestore::Both,
        )
        .await
        .unwrap();
    match reply.as_slice() {
        [
            ServerEvent::HistoryRefused {
                reason: rb_ipc::HistoryRefusal::WorkRunning,
                message,
                ..
            },
        ] => assert!(message.contains(&other), "names the session: {message}"),
        other => panic!("a turn under the workspace is work in it: {other:?}"),
    }
    assert_eq!(read(&s.work.join("a.txt")), "two\n");
    assert!(s.work.join("b.txt").exists(), "nothing was restored");

    held.token().cancel();
    drop(held);
    let (removed, code, _) = rewound(
        &s.app,
        &s,
        &listed[1].message_id,
        revision,
        SnapshotRestore::Both,
    )
    .await;
    assert_eq!(removed, 4);
    code.expect("the files were restored once the workspace was idle");
}

/// An armed monitor and an idle team in the workspace are not work in the
/// files' way: neither is writing them, and refusing restores for as long
/// as they stand would lock the workspace out of its own history.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_idle_team_or_an_armed_monitor_in_the_workspace_does_not_block_a_restore() {
    let s = two_turn_workspace().await;
    let (revision, listed) = turns(&s.app, &s.id).await;
    let other = other_session_in(&s.app, &s.work).await;

    // An idle team the other session leads.
    s.app
        .team_runtime
        .teams
        .write()
        .await
        .create(crate::teams::RuntimeTeam {
            id: "team-1".into(),
            name: "the team".into(),
            session_id: other.clone(),
            lead: None,
            members: [(
                "scout".to_string(),
                crate::teams::RuntimeTeamMember {
                    name: "scout".into(),
                    agent: "scout".into(),
                    status: crate::teams::TeamMemberStatus::Idle,
                },
            )]
            .into_iter()
            .collect(),
            policy: rb_agent::agents::TeamPolicy::default(),
        })
        .expect("create the team");

    // A monitor the other session armed, still polling.
    s.app
        .monitors
        .insert_for_test(crate::jobs::Monitor {
            id: "mon-1".into(),
            parent_session_id: other.clone(),
            config: crate::jobs::MonitorConfig {
                command: "true".into(),
                cwd: s.work.clone(),
                every: std::time::Duration::from_secs(60),
                timeout: std::time::Duration::from_secs(600),
                check_timeout: std::time::Duration::from_secs(10),
                success: crate::jobs::MonitorPredicate {
                    exit_code: Some(0),
                    output_contains: None,
                },
                failure: None,
            },
            cancel: tokio_util::sync::CancellationToken::new(),
            handle: tokio::sync::Mutex::new(None),
            status: tokio::sync::Mutex::new(rb_ipc::MonitorStatus::Armed),
        })
        .await;

    let (removed, code, notice) = rewound(
        &s.app,
        &s,
        &listed[1].message_id,
        revision,
        SnapshotRestore::Both,
    )
    .await;
    assert_eq!(removed, 4);
    assert!(notice.is_none(), "{notice:?}");
    let code = code.expect("neither an idle team nor an armed monitor holds the files");
    assert_eq!(code.restored, ["a.txt"], "{code:?}");
    assert_eq!(code.removed, ["b.txt"], "{code:?}");
}

/// `/redo` puts the workspace files back the way they were right before the
/// last code restore — hand edits made after the last turn included — and
/// cuts nothing from the transcript.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rewind_then_redo_puts_the_files_back() {
    let s = two_turn_workspace().await;
    let (revision, listed) = turns(&s.app, &s.id).await;
    // A hand edit after the last turn: the state right before the rewind
    // holds it, so the redo brings it back.
    std::fs::write(s.work.join("hand.txt"), "made by hand\n").expect("hand edit");

    let (removed, code, _) = rewound(
        &s.app,
        &s,
        &listed[1].message_id,
        revision,
        SnapshotRestore::Both,
    )
    .await;
    assert_eq!(removed, 4, "the turn is cut");
    let code = code.expect("the files were restored");
    assert_eq!(code.removed, ["b.txt", "hand.txt"], "{code:?}");
    assert!(!s.work.join("hand.txt").exists());
    assert_eq!(read(&s.work.join("a.txt")), "one\n");

    let (removed, code, notice) = redo(&s.app, &s).await;
    assert_eq!(removed, 0, "the redo cuts nothing");
    assert!(notice.is_none(), "{notice:?}");
    let code = code.expect("the files were put back");
    assert_eq!(code.restored, ["a.txt", "b.txt", "hand.txt"], "{code:?}");
    assert_eq!(read(&s.work.join("a.txt")), "two\n");
    assert_eq!(read(&s.work.join("hand.txt")), "made by hand\n");
    assert!(s.work.join("b.txt").exists());

    // The transcript still holds exactly the turns that survived the
    // rewind: the redo touched only the files.
    let live = s.handle.lock().await;
    let prompts: Vec<String> = live
        .messages
        .iter()
        .filter(|m| m.role == Role::User)
        .filter_map(|m| {
            m.content.iter().find_map(|b| match b {
                ContentBlock::Text { text } => Some(text.clone()),
                _ => None,
            })
        })
        .collect();
    drop(live);
    assert_eq!(prompts, ["turn 1"]);
}

/// `/redo` with nothing to put back is refused with the reason.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn redo_without_a_restore_says_so() {
    let s = two_turn_workspace().await;
    let reply = s.app.clone().redo_restore(&s.id).await.unwrap();
    match reply.as_slice() {
        [ServerEvent::HistoryRefused { message, .. }] => {
            assert!(message.contains("no code restore"), "{message}")
        }
        other => panic!("expected a refusal: {other:?}"),
    }
}

/// A turn that runs after a restore is new work on the workspace: its
/// keyed snapshot empties the redo stack, so a `/redo` over it says there
/// is nothing to put back instead of silently replacing its files.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_turn_after_a_restore_leaves_nothing_to_redo() {
    let s = two_turn_workspace().await;
    let (revision, listed) = turns(&s.app, &s.id).await;

    let (removed, code, _) = rewound(
        &s.app,
        &s,
        &listed[1].message_id,
        revision,
        SnapshotRestore::Both,
    )
    .await;
    assert_eq!(removed, 4);
    code.expect("the files were restored");
    assert_eq!(read(&s.work.join("a.txt")), "one\n");

    // The user edits the prompt and sends it again: the turn's keyed
    // snapshot is the new baseline.
    send(&s, "turn 3").await;
    assert_eq!(
        read(&s.work.join("a.txt")),
        "one\n",
        "the turn changes no file"
    );

    let reply = s.app.clone().redo_restore(&s.id).await.unwrap();
    match reply.as_slice() {
        [ServerEvent::HistoryRefused { message, .. }] => {
            assert!(message.contains("no code restore"), "{message}")
        }
        other => panic!("a new turn empties the redo stack: {other:?}"),
    }
    assert_eq!(read(&s.work.join("a.txt")), "one\n", "no file was touched");
}

/// A `/redo` must not revert another session's turns: A restores, B — a
/// session of its own in the same workspace — runs a turn between A's
/// restore and A's `/redo`, and the redo refuses. The busy guard only
/// covers B while it works; the shadow repo's turn count covers what B
/// left behind.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_redo_refuses_over_another_sessions_turn_in_the_workspace() {
    let s = two_turn_workspace().await;
    // A second session opened the way a client opens one, with snapshots
    // on through the config dir's init.
    let init = s.app.paths_for_test().config_dir.join("init.lua");
    std::fs::write(
        &init,
        "rb.providers.register(\"anthropic\")\nrb.opt.snapshots = { enabled = true }\n",
    )
    .expect("config init");
    let (provider, model) = s.app.default_selection().await;
    let events = s
        .app
        .clone()
        .open_session(None, provider, model, s.work.to_string_lossy().into_owned())
        .await
        .expect("open the other session");
    let other = events
        .iter()
        .find_map(|event| match event {
            ServerEvent::SessionOpened { session_id, .. } => Some(session_id.clone()),
            _ => None,
        })
        .expect("the other session opened");

    let (revision, listed) = turns(&s.app, &s.id).await;
    let (removed, code, _) = rewound(
        &s.app,
        &s,
        &listed[1].message_id,
        revision,
        SnapshotRestore::Both,
    )
    .await;
    assert_eq!(removed, 4);
    code.expect("the files were restored");
    assert_eq!(read(&s.work.join("a.txt")), "one\n");

    // B's turn works the same files and finishes; nothing of A's is
    // running when A asks again.
    std::fs::write(s.work.join("shared.txt"), "by the other session\n").expect("B edits");
    let runner = TurnRunner::new(s.app.clone());
    let cancel = runner.claim(&other).await.expect("claim B's turn slot");
    let bus = s.app.get_bus(&other).await.expect("B's bus");
    runner
        .run(
            other.clone(),
            bus,
            cancel,
            TurnWork::Message(vec![ContentBlock::Text {
                text: "b turn".to_string(),
            }]),
        )
        .await;

    let reply = s.app.clone().redo_restore(&s.id).await.unwrap();
    match reply.as_slice() {
        [ServerEvent::HistoryRefused { message, .. }] => assert!(
            message.contains("another session or a later turn"),
            "{message}"
        ),
        other => panic!("a redo must not step over the other session: {other:?}"),
    }
    assert_eq!(
        read(&s.work.join("shared.txt")),
        "by the other session\n",
        "no file of B's was put back over"
    );
}

/// The turn listing says why a refused workspace shows zero file counts, so
/// a picker says snapshots are unavailable instead of "no files changed".
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_workspace_says_why_in_the_turn_list() {
    let s = session("rb.opt.snapshots = { enabled = true, max_files = 1 }").await;
    std::fs::write(s.work.join("a.txt"), "one\n").expect("write a");
    std::fs::write(s.work.join("b.txt"), "two\n").expect("write b");
    send(&s, "turn 1").await;

    let mut events = s.app.list_turns(&s.id).await.unwrap();
    match events.remove(0) {
        ServerEvent::TurnList {
            snapshot_refusal,
            turns,
            ..
        } => {
            let reason = snapshot_refusal.expect("the refusal is in the listing");
            assert!(reason.contains("max_files"), "{reason}");
            assert_eq!(turns[0].files_changed, 0);
        }
        other => panic!("expected a TurnList: {other:?}"),
    }
}
