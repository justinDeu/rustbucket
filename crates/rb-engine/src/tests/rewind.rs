//! Rewind and fork on a live session: what the next request carries, what
//! the session goes back to, who may do it and when, and what survives on
//! disk.

use super::*;
use crate::testing::{FnProvider, TestSession, test_session, text};
use rb_ipc::{HistoryOp, HistoryRefusal};

/// A session that answers every turn with `reply N`, plus the requests the
/// model was sent.
async fn session() -> (
    TestSession,
    Arc<std::sync::Mutex<Vec<rb_providers::ProviderRequest>>>,
) {
    session_with("").await
}

/// [`session`] whose runtime also evaluates `lua`.
async fn session_with(
    lua: &str,
) -> (
    TestSession,
    Arc<std::sync::Mutex<Vec<rb_providers::ProviderRequest>>>,
) {
    let (provider, requests) = FnProvider::new(|n, _| text(&format!("reply {n}")));
    let s = test_session(fake_config(), provider, "regular", lua).await;
    (s, requests)
}

async fn turns(app: &Arc<Engine>, id: &str) -> (u64, Vec<rb_ipc::TurnInfo>) {
    match app.list_turns(id).await.unwrap().remove(0) {
        ServerEvent::TurnList {
            revision, turns, ..
        } => (revision, turns),
        other => panic!("expected TurnList, got {other:?}"),
    }
}

fn refusal(events: Vec<ServerEvent>) -> (HistoryOp, HistoryRefusal) {
    match &events[..] {
        [ServerEvent::HistoryRefused { op, reason, .. }] => (*op, *reason),
        other => panic!("expected one HistoryRefused, got {other:?}"),
    }
}

fn user_texts(messages: &[rb_providers::ProviderMessage]) -> Vec<String> {
    messages
        .iter()
        .filter(|m| m.role == Role::User)
        .flat_map(|m| m.content.iter())
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn after_a_rewind_the_next_request_carries_the_turns_that_stayed() {
    let (s, requests) = session().await;
    for n in 1..=4 {
        s.send(&format!("turn {n}"), CancellationToken::new()).await;
    }
    let (revision, listed) = turns(&s.app, &s.id).await;
    assert_eq!(listed.len(), 4);
    assert_eq!(listed[2].preview, "turn 3");

    let events = s
        .app
        .clone()
        .rewind_session(
            &s.id,
            &listed[2].message_id,
            revision,
            rb_ipc::SnapshotRestore::Conversation,
        )
        .await
        .unwrap();
    assert!(events.is_empty(), "the bus carries the result: {events:?}");

    s.send("turn 5", CancellationToken::new()).await;
    let sent = requests.lock().unwrap();
    let last = sent.last().unwrap();
    assert_eq!(
        user_texts(&last.messages),
        ["turn 1", "turn 2", "turn 5"],
        "turns 3 and 4 are gone from what the model reads"
    );
    // Three assistant answers: replies to turns 1 and 2, then the new one.
    assert_eq!(
        last.messages
            .iter()
            .filter(|m| m.role == Role::Assistant)
            .count(),
        2
    );
}

#[tokio::test]
async fn a_rewind_goes_back_to_the_model_effort_and_mode_of_the_turns_that_stay() {
    let (s, _requests) = session_with(r#"rb.providers.register("anthropic")"#).await;
    let default = s.app.session_selection(&s.id).await;
    let runtime = s.app.get_runtime(&s.id).await.unwrap();

    s.send("turn 1", CancellationToken::new()).await;
    s.send("turn 2", CancellationToken::new()).await;

    // Before turn 3 the user changes everything the rewind restores.
    let (other, _) = FnProvider::new(|_, _| text("from the other model"));
    s.app
        .providers
        .select(
            &s.id,
            ProviderSlot {
                provider: other,
                name: default.0.clone(),
                model: "another-model".to_string(),
            },
        )
        .await;
    runtime.set_mode("plan".to_string()).await;
    s.handle.lock().await.reasoning_effort = Some(rb_schema::model::ReasoningEffort::Max);
    s.send("turn 3", CancellationToken::new()).await;
    s.send("turn 4", CancellationToken::new()).await;

    let (revision, listed) = turns(&s.app, &s.id).await;
    s.app
        .clone()
        .rewind_session(
            &s.id,
            &listed[2].message_id,
            revision,
            rb_ipc::SnapshotRestore::Conversation,
        )
        .await
        .unwrap();

    assert_eq!(s.app.session_selection(&s.id).await, default);
    assert_eq!(runtime.current_mode().await, "regular");
    let record = s.handle.lock().await.clone();
    assert_eq!(record.reasoning_effort, None);
    assert_eq!(record.model_name, default.1);
    assert_eq!(record.messages.len(), 4);
    assert_eq!(record.revision, 1);
}

#[tokio::test]
async fn a_rewind_interleaved_with_reload_stamps_the_installed_runtime_mode() {
    rewind_interleaved_with_reload("regular").await;
}

#[tokio::test]
async fn a_rewind_interleaved_with_reload_removing_the_restored_mode_keeps_plan() {
    rewind_interleaved_with_reload("custom").await;
}

async fn rewind_interleaved_with_reload(restored: &str) {
    let (s, _) =
        session_with(r#"rb.permissions.register_mode("custom", { default = "ask", rules = {} })"#)
            .await;
    s.app
        .get_runtime(&s.id)
        .await
        .unwrap()
        .set_mode(restored.into())
        .await;
    s.send("turn 1", CancellationToken::new()).await;
    s.send("turn 2", CancellationToken::new()).await;
    let (revision, listed) = turns(&s.app, &s.id).await;
    s.app
        .set_permission_mode(&s.id, "plan".into())
        .await
        .unwrap();
    let captured = s.app.get_runtime(&s.id).await.unwrap();
    let bus = s.app.get_bus(&s.id).await.unwrap();
    bus.seed_status(rb_schema::status::StatusSnapshot {
        mode: "plan".into(),
        ..Default::default()
    });
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    bus.attach(tx);

    // Hold the record until rewind has captured its runtime and claimed the
    // turn slot. Rebuild takes no record lock, so it can replace that runtime.
    let commands = s.app.list_commands(&s.id).await.unwrap();
    let record = s.handle.lock().await;
    let rewind = tokio::spawn({
        let app = s.app.clone();
        let id = s.id.clone();
        let message_id = listed[1].message_id.clone();
        async move {
            app.rewind_session(
                &id,
                &message_id,
                revision,
                rb_ipc::SnapshotRestore::Conversation,
            )
            .await
        }
    });
    tokio::time::timeout(Duration::from_secs(5), async {
        while !s.app.turn_running(&s.id) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let rebuilt = s.app.rebuild_runtime(&s.id, None, true).await.unwrap();
    let reload_stamp = rebuilt
        .events(&s.id, commands)
        .into_iter()
        .find_map(|event| match event {
            ServerEvent::PermissionsReloaded { mode_stamp, .. } => mode_stamp,
            _ => None,
        })
        .unwrap();
    let installed = s.app.get_runtime(&s.id).await.unwrap();
    assert!(!Arc::ptr_eq(&captured, &installed));
    drop(record);
    tokio::time::timeout(Duration::from_secs(5), rewind)
        .await
        .unwrap()
        .unwrap()
        .unwrap();

    assert_eq!(captured.current_mode().await, "plan");
    let expected = if restored == "custom" {
        "plan"
    } else {
        "regular"
    };
    assert_eq!(installed.current_mode().await, expected);
    assert_eq!(s.app.status_snapshot(&s.id).await.unwrap().mode, expected);
    let saved = s.app.store.peek(&s.id).await.unwrap();
    assert_eq!(saved.permission_mode.as_deref(), Some(expected));
    assert_eq!(saved.messages.len(), 2);
    assert_eq!(
        s.handle.lock().await.permission_mode.as_deref(),
        Some(expected)
    );
    let events = std::iter::from_fn(|| rx.try_recv().ok())
        .flat_map(|message| message.to_server_events())
        .filter(|event| matches!(event, ServerEvent::SessionRewound { .. }))
        .collect::<Vec<_>>();
    let [
        ServerEvent::SessionRewound {
            permission_mode,
            mode_stamp: Some(stamp),
            notice,
            ..
        },
    ] = &events[..]
    else {
        panic!("expected stamped SessionRewound, got {events:?}");
    };
    assert_eq!(permission_mode, expected);
    if restored == "custom" {
        assert!(
            notice
                .as_deref()
                .unwrap()
                .contains("custom no longer exists")
        );
    } else {
        assert!(notice.is_none());
    }
    let (_, snapshot_stamp) = s.app.permission_mode_snapshot(&s.id).await.unwrap();
    assert_eq!(stamp, &snapshot_stamp);
    assert_eq!(stamp.incarnation, reload_stamp.incarnation);
    assert!(stamp.revision > reload_stamp.revision);
}

/// A rewind back to turns that ran in auto, once auto's reviewer is no
/// longer named, keeps the session's mode, saves nothing new, and says why;
/// the session wants auto again once the reviewer is named.
#[tokio::test]
async fn a_rewind_to_auto_without_a_reviewer_keeps_the_mode_and_says_why() {
    let (s, _requests) = session().await;
    let runtime = s.app.get_runtime(&s.id).await.unwrap();
    s.app
        .set_permission_mode(&s.id, "auto".into())
        .await
        .unwrap();
    s.send("turn 1", CancellationToken::new()).await;
    s.send("turn 2", CancellationToken::new()).await;
    s.app
        .set_permission_mode(&s.id, "plan".into())
        .await
        .unwrap();
    s.send("turn 3", CancellationToken::new()).await;
    // Auto's reviewer goes, as an edit to the config would take it.
    runtime
        .host
        .registry()
        .lock()
        .unwrap()
        .mode_mut("auto")
        .unwrap()
        .auto_review
        .as_mut()
        .unwrap()
        .provider = None;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    s.app.attach_writer(&s.id, tx).await.unwrap();

    let (revision, listed) = turns(&s.app, &s.id).await;
    s.app
        .clone()
        .rewind_session(
            &s.id,
            &listed[2].message_id,
            revision,
            rb_ipc::SnapshotRestore::Conversation,
        )
        .await
        .unwrap();
    assert_eq!(runtime.current_mode().await, "plan");
    assert_eq!(
        s.app
            .store
            .load(&s.id)
            .await
            .unwrap()
            .permission_mode
            .as_deref(),
        Some("plan"),
        "a mode that cannot run is not saved"
    );
    let mut told = String::new();
    while let Ok(message) = rx.try_recv() {
        told.push_str(&format!("{message:?}\n"));
    }
    assert!(told.contains("ModeUnavailable"), "{told}");
    // A reload from the config, which names the reviewer, runs auto.
    s.app.reload_permissions(&s.id).await.expect("reload");
    assert_eq!(
        s.app.get_runtime(&s.id).await.unwrap().current_mode().await,
        "auto"
    );
}

#[tokio::test]
async fn a_rewind_that_cannot_restore_the_model_says_so_and_keeps_the_current_one() {
    // The session's registry does not register the provider turn 1 ran on.
    let (s, _requests) = session().await;
    let default = s.app.session_selection(&s.id).await;
    s.send("turn 1", CancellationToken::new()).await;
    let (other, _) = FnProvider::new(|_, _| text("other"));
    s.app
        .providers
        .select(
            &s.id,
            ProviderSlot {
                provider: other,
                name: default.0.clone(),
                model: "another-model".to_string(),
            },
        )
        .await;
    s.send("turn 2", CancellationToken::new()).await;

    let bus = s.app.get_bus(&s.id).await.unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    bus.attach(tx);
    let (revision, listed) = turns(&s.app, &s.id).await;
    s.app
        .clone()
        .rewind_session(
            &s.id,
            &listed[1].message_id,
            revision,
            rb_ipc::SnapshotRestore::Conversation,
        )
        .await
        .unwrap();

    assert_eq!(s.app.session_selection(&s.id).await.1, "another-model");
    let events = rx.try_recv().unwrap().to_server_events();
    let [ServerEvent::SessionRewound { notice, model, .. }] = &events[..] else {
        panic!("expected SessionRewound, got {events:?}");
    };
    assert_eq!(model, "another-model");
    let notice = notice.as_deref().expect("a notice");
    assert!(notice.contains("could not go back"), "{notice}");
}

#[tokio::test]
async fn a_rewind_before_a_later_change_keeps_that_change() {
    let (s, _requests) = session().await;
    let runtime = s.app.get_runtime(&s.id).await.unwrap();
    s.send("turn 1", CancellationToken::new()).await;
    runtime.set_mode("plan".to_string()).await;
    s.send("turn 2", CancellationToken::new()).await;
    s.send("turn 3", CancellationToken::new()).await;
    runtime.set_mode("regular".to_string()).await;

    let (revision, listed) = turns(&s.app, &s.id).await;
    s.app
        .clone()
        .rewind_session(
            &s.id,
            &listed[2].message_id,
            revision,
            rb_ipc::SnapshotRestore::Conversation,
        )
        .await
        .unwrap();
    assert_eq!(
        runtime.current_mode().await,
        "plan",
        "turn 2 ran in plan mode"
    );
}

#[tokio::test]
async fn every_attached_client_gets_one_rewound_event_with_the_whole_new_state() {
    let (s, _requests) = session().await;
    s.send("turn 1", CancellationToken::new()).await;
    s.send("turn 2", CancellationToken::new()).await;
    let bus = s.app.get_bus(&s.id).await.unwrap();
    let (tx_a, mut rx_a) = tokio::sync::mpsc::unbounded_channel();
    let (tx_b, mut rx_b) = tokio::sync::mpsc::unbounded_channel();
    bus.attach(tx_a);
    bus.attach(tx_b);

    let (revision, listed) = turns(&s.app, &s.id).await;
    s.app
        .clone()
        .rewind_session(
            &s.id,
            &listed[1].message_id,
            revision,
            rb_ipc::SnapshotRestore::Conversation,
        )
        .await
        .unwrap();

    for rx in [&mut rx_a, &mut rx_b] {
        let message = rx.try_recv().expect("one event");
        assert!(rx.try_recv().is_err(), "exactly one");
        let events = message.to_server_events();
        match &events[..] {
            [
                ServerEvent::SessionRewound {
                    messages,
                    removed_messages,
                    permission_mode,
                    revision,
                    ..
                },
            ] => {
                assert_eq!(messages.len(), 2);
                assert_eq!(*removed_messages, 2);
                assert_eq!(permission_mode, "regular");
                assert_eq!(*revision, 1 << 32 | 2);
            }
            other => panic!("expected SessionRewound, got {other:?}"),
        }
    }
}

#[tokio::test]
async fn a_rewind_is_refused_while_a_turn_runs() {
    let (s, _requests) = session().await;
    s.send("turn 1", CancellationToken::new()).await;
    let (revision, listed) = turns(&s.app, &s.id).await;
    let held = TurnRunner::new(s.app.clone()).claim(&s.id).await;
    assert!(held.is_some());

    let events = s
        .app
        .clone()
        .rewind_session(
            &s.id,
            &listed[0].message_id,
            revision,
            rb_ipc::SnapshotRestore::Conversation,
        )
        .await
        .unwrap();
    assert_eq!(
        refusal(events),
        (HistoryOp::Rewind, HistoryRefusal::TurnRunning)
    );
    assert_eq!(s.handle.lock().await.messages.len(), 2, "nothing changed");
    // The refused rewind did not take the slot from the turn.
    assert!(s.app.turn_running(&s.id));
}

#[tokio::test]
async fn a_rewind_is_refused_while_an_approval_waits() {
    let (s, _requests) = session().await;
    s.send("turn 1", CancellationToken::new()).await;
    let (revision, listed) = turns(&s.app, &s.id).await;
    s.app.pending_approvals().lock().await.insert(
        "ap-1".to_string(),
        PendingApproval {
            session_id: s.id.clone(),
            standing: true,
            tool_use_id: "call-1".to_string(),
            tool_name: "shell".to_string(),
            args: serde_json::json!({}),
            tool_asked: true,
            scope: Vec::new(),
            settled: Vec::new(),
            turn: None,
        },
    );
    let events = s
        .app
        .clone()
        .rewind_session(
            &s.id,
            &listed[0].message_id,
            revision,
            rb_ipc::SnapshotRestore::Conversation,
        )
        .await
        .unwrap();
    assert_eq!(
        refusal(events),
        (HistoryOp::Rewind, HistoryRefusal::ApprovalPending)
    );
}

#[tokio::test]
async fn a_rewind_with_a_stale_revision_or_an_unknown_turn_changes_nothing() {
    let (s, _requests) = session().await;
    s.send("turn 1", CancellationToken::new()).await;
    s.send("turn 2", CancellationToken::new()).await;
    let (revision, listed) = turns(&s.app, &s.id).await;

    // Another client sent a message after this one listed the turns.
    s.send("turn 3", CancellationToken::new()).await;
    let events = s
        .app
        .clone()
        .rewind_session(
            &s.id,
            &listed[0].message_id,
            revision,
            rb_ipc::SnapshotRestore::Conversation,
        )
        .await
        .unwrap();
    assert_eq!(
        refusal(events),
        (HistoryOp::Rewind, HistoryRefusal::StaleRevision)
    );

    let (revision, _) = turns(&s.app, &s.id).await;
    let answer = s.handle.lock().await.messages[1].id.clone();
    for id in [answer.as_str(), "nope"] {
        let events = s
            .app
            .clone()
            .rewind_session(&s.id, id, revision, rb_ipc::SnapshotRestore::Conversation)
            .await
            .unwrap();
        assert_eq!(
            refusal(events),
            (HistoryOp::Rewind, HistoryRefusal::UnknownTurn)
        );
    }
    assert_eq!(s.handle.lock().await.messages.len(), 6);
}

#[tokio::test]
async fn a_rewind_needs_the_session_open() {
    let app = Arc::new(build_engine(fake_config()).expect("build_engine"));
    let events = app
        .clone()
        .rewind_session("no-such", "m1", 0, rb_ipc::SnapshotRestore::Conversation)
        .await
        .unwrap();
    assert_eq!(
        refusal(events),
        (HistoryOp::Rewind, HistoryRefusal::NotOpen)
    );
}

#[tokio::test]
async fn a_failed_first_fork_save_refuses_the_copy_and_keeps_the_source() {
    let (s, _) = session().await;
    s.send("turn 1", CancellationToken::new()).await;
    let source = s.app.store.session_dir(&s.id).unwrap();
    let workspace = source.parent().unwrap();
    let parked = workspace.with_extension("saved");
    // A regular file in the way denies creation even when running as root.
    std::fs::rename(workspace, &parked).unwrap();
    std::fs::write(workspace, b"blocked").unwrap();
    let result = s.app.fork_session(&s.id, None, None).await;
    std::fs::remove_file(workspace).unwrap();
    std::fs::rename(parked, workspace).unwrap();
    assert_eq!(
        refusal(result.unwrap()),
        (HistoryOp::Fork, HistoryRefusal::CopyFailed)
    );
    assert_eq!(s.app.store.list().await.unwrap().len(), 1);
    assert!(matches!(
        s.app
            .fork_session(&s.id, None, None)
            .await
            .unwrap()
            .as_slice(),
        [ServerEvent::SessionForked { .. }]
    ));
}

#[tokio::test]
async fn a_rewind_that_cannot_be_saved_leaves_the_live_session_alone() {
    let (s, _requests) = session().await;
    s.send("turn 1", CancellationToken::new()).await;
    s.send("turn 2", CancellationToken::new()).await;
    let (revision, listed) = turns(&s.app, &s.id).await;
    s.app
        .set_permission_mode(&s.id, "plan".into())
        .await
        .unwrap();
    let before = s.app.permission_mode_snapshot(&s.id).await.unwrap();
    let bus = s.app.get_bus(&s.id).await.unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    bus.attach(tx);

    // A directory where the log should be makes the append fail.
    let log = s.app.store.log_path(&s.id);
    std::fs::remove_file(&log).unwrap();
    std::fs::create_dir(&log).unwrap();

    let result = s
        .app
        .clone()
        .rewind_session(
            &s.id,
            &listed[1].message_id,
            revision,
            rb_ipc::SnapshotRestore::Conversation,
        )
        .await;
    assert!(result.is_err(), "{result:?}");
    let record = s.handle.lock().await.clone();
    assert_eq!(record.messages.len(), 4);
    assert_eq!(record.revision, 0);
    assert_eq!(s.app.permission_mode_snapshot(&s.id).await.unwrap(), before);
    assert!(rx.try_recv().is_err(), "failed save must not publish a cut");
    // The slot is free again.
    assert!(s.app.running_turns() == 0);
}

#[tokio::test]
async fn resume_after_a_rewind_replays_the_rewound_path() {
    let (s, _requests) = session().await;
    for n in 1..=3 {
        s.send(&format!("turn {n}"), CancellationToken::new()).await;
    }
    let (revision, listed) = turns(&s.app, &s.id).await;
    s.app
        .clone()
        .rewind_session(
            &s.id,
            &listed[1].message_id,
            revision,
            rb_ipc::SnapshotRestore::Conversation,
        )
        .await
        .unwrap();
    s.send("after", CancellationToken::new()).await;

    let loaded = s.app.store.load(&s.id).await.unwrap();
    let texts: Vec<String> = loaded
        .messages
        .iter()
        .filter(|m| rb_agent::session::rewind::is_user_turn(m))
        .map(rb_agent::session::rewind::prompt_text)
        .collect();
    assert_eq!(texts, ["turn 1", "after"]);
    assert_eq!(loaded.revision, 1);
    assert_eq!(
        loaded.history_revision(),
        s.handle.lock().await.history_revision()
    );
    // The settings entry of turn 1 survived the cut and the new turn added
    // none, because nothing changed.
    assert_eq!(loaded.turn_settings.len(), 1);
}

#[tokio::test]
async fn a_rewind_makes_the_model_read_a_file_again() {
    let (s, _requests) = session().await;
    let runtime = s.app.get_runtime(&s.id).await.unwrap();
    s.send("turn 1", CancellationToken::new()).await;
    let cache = runtime.tool_state.get::<rb_tools::ReadCache>().unwrap();
    cache.lock().await.insert(
        "/work/a.rs".into(),
        rb_tools::ReadRecord {
            read_at: std::time::SystemTime::now(),
            mtime: std::time::SystemTime::now(),
            bytes: 0,
            sha256: [0; 32],
        },
    );

    let (revision, listed) = turns(&s.app, &s.id).await;
    s.app
        .clone()
        .rewind_session(
            &s.id,
            &listed[0].message_id,
            revision,
            rb_ipc::SnapshotRestore::Conversation,
        )
        .await
        .unwrap();
    assert!(cache.lock().await.is_empty());
}

#[tokio::test]
async fn a_fork_continues_on_its_own_and_names_its_parent() {
    let (s, requests) = session().await;
    for n in 1..=3 {
        s.send(&format!("turn {n}"), CancellationToken::new()).await;
    }
    let parent_before = std::fs::read(s.app.store.log_path(&s.id)).unwrap();
    let (revision, listed) = turns(&s.app, &s.id).await;

    let events = s
        .app
        .fork_session(&s.id, Some(&listed[2].message_id), Some(revision))
        .await
        .unwrap();
    let (fork_id, count) = match &events[..] {
        [
            ServerEvent::SessionForked {
                source_session_id,
                session_id,
                message_count,
            },
        ] => {
            assert_eq!(source_session_id, &s.id);
            (session_id.clone(), *message_count)
        }
        other => panic!("expected SessionForked, got {other:?}"),
    };
    assert_eq!(count, 4);
    assert_eq!(
        std::fs::read(s.app.store.log_path(&s.id)).unwrap(),
        parent_before,
        "the source is byte for byte what it was"
    );

    let fork = s.app.store.load(&fork_id).await.unwrap();
    let lineage = fork.lineage.clone().expect("lineage");
    assert_eq!(lineage.parent_session_id, s.id);
    assert_eq!(
        lineage.cut_before_message_id.as_deref(),
        Some(listed[2].message_id.as_str())
    );
    assert_eq!(fork.messages.len(), 4);
    assert_eq!(fork.usage_total.total_tokens(), 0);

    // The listing shows the fork under its parent's name.
    let summaries = s
        .app
        .list_sessions(&SessionFilter::default())
        .await
        .unwrap();
    let summary = summaries.iter().find(|x| x.id == fork_id).unwrap();
    assert_eq!(summary.forked_from.as_deref(), Some(s.id.as_str()));
    assert_eq!(summary.copied_turns, Some(2));
    let title = summary.title.as_ref().expect("a fork has a title");
    assert!(title.text.ends_with("(fork)"), "{title:?}");

    // Both go on: the parent with a turn 4, the fork opened and given its
    // own message. Neither sees the other's.
    s.send("parent only", CancellationToken::new()).await;
    let parent = s.handle.lock().await.clone();
    assert_eq!(parent.messages.len(), 8);

    let mut live_fork = fork.clone();
    live_fork
        .messages
        .push(rb_schema::transcript::TranscriptMessage::user_text(
            "fork only",
        ));
    s.app.store.save(&live_fork).await.unwrap();
    let reread = s.app.store.load(&fork_id).await.unwrap();
    assert_eq!(reread.messages.len(), 5);
    let source = s.app.store.load(&s.id).await.unwrap();
    assert_eq!(source.messages.len(), 8);
    assert!(!source.messages.iter().any(|m| {
        m.content
            .iter()
            .any(|b| matches!(b, ContentBlock::Text { text } if text == "fork only"))
    }));
    drop(requests);
}

#[tokio::test]
async fn a_replacement_prompt_never_inherits_an_old_fork() {
    let (s, _requests) = session().await;
    s.send("first", CancellationToken::new()).await;
    s.app.rename_session(&s.id, "Plan").await.unwrap();
    let (revision, prompts) = turns(&s.app, &s.id).await;
    let events = s
        .app
        .fork_session(&s.id, None, Some(revision))
        .await
        .unwrap();
    let [ServerEvent::SessionForked { session_id, .. }] = &events[..] else {
        panic!("expected a fork, got {events:?}");
    };
    let fork = s.app.store.peek(session_id).await.unwrap();
    assert_eq!(fork.title.unwrap().text, "Plan (fork)");
    s.app
        .clone()
        .rewind_session(
            &s.id,
            &prompts[0].message_id,
            revision,
            rb_ipc::SnapshotRestore::Conversation,
        )
        .await
        .unwrap();
    // Same ordinal and text, different message id.
    s.send("first", CancellationToken::new()).await;
    for id in [&s.id, session_id] {
        let events = s.app.list_turns(id).await.unwrap();
        let [ServerEvent::TurnList { branches, .. }] = &events[..] else {
            panic!("expected turns, got {events:?}");
        };
        assert_eq!(branches.len(), 1);
        assert_eq!(branches[0].after_turn, None);
    }
}

#[tokio::test]
async fn a_fork_of_a_session_that_is_only_on_disk_copies_it_whole() {
    let app = Arc::new(build_engine(fake_config()).expect("build_engine"));
    let mut record = SessionRecord::new("anthropic", "claude-sonnet-4-5", "/work");
    record
        .messages
        .push(rb_schema::transcript::TranscriptMessage::user_text("hello"));
    record
        .messages
        .push(rb_schema::transcript::TranscriptMessage::assistant_text(
            "hi",
        ));
    app.store.save(&record).await.unwrap();

    let events = app.fork_session(&record.id, None, None).await.unwrap();
    let [ServerEvent::SessionForked { session_id, .. }] = &events[..] else {
        panic!("expected SessionForked, got {events:?}");
    };
    let fork = app.store.load(session_id).await.unwrap();
    assert_eq!(fork.messages.len(), 2);
    assert_eq!(fork.working_dir.as_deref(), Some("/work"));

    assert!(
        app.fork_session("no-such-session", None, None)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn a_fork_is_refused_while_a_turn_runs_and_for_an_unknown_turn() {
    let (s, _requests) = session().await;
    s.send("turn 1", CancellationToken::new()).await;
    let held = TurnRunner::new(s.app.clone()).claim(&s.id).await;
    assert!(held.is_some());
    let events = s.app.fork_session(&s.id, None, None).await.unwrap();
    assert_eq!(
        refusal(events),
        (HistoryOp::Fork, HistoryRefusal::TurnRunning)
    );
    s.app.free_turn_for_test(&s.id);

    let busy = s.handle.lock().await;
    let events = tokio::time::timeout(
        Duration::from_secs(2),
        s.app.fork_session(&s.id, None, None),
    )
    .await
    .expect("fork must not block the connection on a busy record")
    .unwrap();
    drop(busy);
    assert_eq!(
        refusal(events),
        (HistoryOp::Fork, HistoryRefusal::TurnRunning)
    );

    let events = s.app.fork_session(&s.id, Some("nope"), None).await.unwrap();
    assert_eq!(
        refusal(events),
        (HistoryOp::Fork, HistoryRefusal::UnknownTurn)
    );
    let events = s.app.fork_session(&s.id, None, Some(7)).await.unwrap();
    assert_eq!(
        refusal(events),
        (HistoryOp::Fork, HistoryRefusal::StaleRevision)
    );
}

#[tokio::test]
async fn list_turns_works_while_a_turn_holds_the_session() {
    let (s, _requests) = session().await;
    s.send("turn 1", CancellationToken::new()).await;
    let _turn_holds_it = s.handle.lock().await;
    let (_, listed) = tokio::time::timeout(Duration::from_secs(2), turns(&s.app, &s.id))
        .await
        .expect("listing must not wait for the session lock");
    assert_eq!(listed.len(), 1);
}
