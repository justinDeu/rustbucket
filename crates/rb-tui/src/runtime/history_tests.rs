//! What the client does around `/rewind` and `/fork`: what it notes when the
//! picker's request goes out, and what it does when the daemon answers. The
//! pickers themselves are Lua (`runtime/ui/lua/rb/ui/turns.lua`).

use super::image_tests::image_ref;
use super::tests::{
    TEST_BUILD, make_runtime, make_runtime_logging, make_runtime_with_client, next_request,
    nothing_sent, sent as logged, submitted,
};
use super::*;
use rb_client::link::memory_link;
use rb_ipc::{HistoryOp, HistoryRefusal, ImageInput, ImagePayload, TurnInfo};

fn turn(index: usize, prompt: &str) -> TurnInfo {
    TurnInfo {
        message_id: format!("m{index}"),
        index,
        created_at: 1_760_000_000,
        preview: prompt.lines().next().unwrap_or("").to_string(),
        prompt: prompt.to_string(),
        images: Vec::new(),
        removed_messages: 8 - 2 * index + 2,
        files_changed: 0,
        snapshot_paths: None,
    }
}

fn list(revision: u64) -> ServerEvent {
    ServerEvent::TurnList {
        session_id: "s-1".into(),
        revision,
        turns: vec![
            turn(1, "fix the parser"),
            turn(2, "add retries\nwith backoff"),
            turn(3, "fix the lexer"),
        ],
        branches: Vec::new(),
        snapshot_refusal: None,
    }
}

/// A runtime that has the daemon's list of turns.
async fn with_turns() -> (
    tempfile::TempDir,
    TuiRuntime,
    tokio::sync::oneshot::Receiver<ClientRequest>,
) {
    let (dir, mut runtime, rx) = make_runtime().await;
    runtime.handle_server_event(list(7)).await.unwrap();
    (dir, runtime, rx)
}

/// What a Lua picker does when the user chooses: the request is a command
/// result.
async fn ask(runtime: &mut TuiRuntime, request: ClientRequest) {
    runtime
        .apply_command_result(CommandResult::Ipc(serde_json::to_value(&request).unwrap()))
        .await
        .unwrap();
}

fn rewind(message_id: &str) -> ClientRequest {
    ClientRequest::RewindSession {
        session_id: "s-1".into(),
        message_id: message_id.into(),
        expected_revision: 7,
        restore: rb_ipc::SnapshotRestore::Conversation,
    }
}

fn fork(message_id: Option<&str>) -> ClientRequest {
    ClientRequest::ForkSession {
        session_id: "s-1".into(),
        expected_revision: message_id.map(|_| 7),
        message_id: message_id.map(str::to_string),
    }
}

fn same(left: ClientRequest, right: ClientRequest) {
    assert_eq!(
        serde_json::to_value(left).unwrap(),
        serde_json::to_value(right).unwrap()
    );
}

async fn sent(rx: tokio::sync::oneshot::Receiver<ClientRequest>) -> ClientRequest {
    tokio::time::timeout(Duration::from_secs(2), rx)
        .await
        .expect("a request was sent")
        .unwrap()
}

#[tokio::test]
async fn the_list_is_kept_in_the_view() {
    let (_dir, runtime, _rx) = with_turns().await;
    assert_eq!(runtime.snapshot.history.revision, 7);
    assert_eq!(runtime.snapshot.history.turns.len(), 3);
}

#[tokio::test]
async fn restoring_only_files_keeps_the_draft_and_does_not_reinsert_images() {
    let (_dir, mut runtime, _rx) = with_turns().await;
    runtime.surface.input.text = "pending draft".into();
    runtime.note_history_request(&ClientRequest::RewindSession {
        session_id: "s-1".into(),
        message_id: "m2".into(),
        expected_revision: 7,
        restore: rb_ipc::SnapshotRestore::Code,
    });
    assert!(runtime.surface.turns.restore_prompt.is_none());
    runtime.after_rewind();
    assert_eq!(runtime.surface.input.text, "pending draft");
}

#[tokio::test]
async fn a_rewind_notes_the_prompt_of_its_turn() {
    let (_dir, mut runtime, rx) = with_turns().await;
    ask(&mut runtime, rewind("m2")).await;
    same(sent(rx).await, rewind("m2"));
    assert_eq!(
        runtime.surface.turns.restore_prompt.as_deref(),
        Some("add retries\nwith backoff")
    );
    assert!(!runtime.surface.turns.awaiting_fork);
}

fn rewound(messages: Vec<rb_ipc::TranscriptMessage>) -> ServerEvent {
    ServerEvent::SessionRewound {
        earlier: 0,
        session_id: "s-1".into(),
        revision: 1 << 32,
        removed_messages: 4,
        messages,
        permission_mode: "plan".into(),
        mode_stamp: None,
        usage_total: Default::default(),
        last_context_tokens: 120,
        session_cost: Some(0.5),
        provider: "anthropic".into(),
        model: "model-a".into(),
        reasoning_effort: None,
        context_window: None,
        code: None,
        notice: None,
    }
}

#[tokio::test]
async fn late_history_replies_cannot_take_another_sessions_draft() {
    let (_dir, mut runtime, _rx) = with_turns().await;
    runtime.note_history_request(&fork(Some("m2")));
    runtime.snapshot.session_id = Some("other".into());
    runtime.complete_switch(None, true).await.unwrap();
    assert!(!runtime.surface.turns.awaiting_fork);
    assert!(runtime.surface.turns.restore_prompt.is_none());
    runtime.surface.input.text = "new session".into();
    runtime.surface.turns.restore_prompt = Some("new prompt".into());
    runtime.surface.turns.awaiting_fork = true;
    runtime
        .handle_server_event(ServerEvent::SessionForked {
            source_session_id: "s-1".into(),
            session_id: "copy".into(),
            message_count: 1,
        })
        .await
        .unwrap();
    runtime.handle_server_event(rewound(vec![])).await.unwrap();
    assert!(runtime.surface.turns.awaiting_fork);
    assert_eq!(runtime.surface.input.text, "new session");
    assert_eq!(
        runtime.surface.turns.restore_prompt.as_deref(),
        Some("new prompt")
    );
}

#[tokio::test]
async fn after_a_rewind_the_prompt_is_back_in_the_input_box() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.surface.turns.restore_prompt = Some("add retries\nwith backoff".into());
    runtime.surface.transcript_cursor = Some("item".into());
    runtime.surface.search_query = Some("old".into());
    runtime.snapshot.transcript.messages = vec![
        rb_ipc::TranscriptMessage::user_text("one"),
        rb_ipc::TranscriptMessage::user_text("two"),
    ];

    runtime
        .handle_server_event(rewound(vec![rb_ipc::TranscriptMessage::user_text("one")]))
        .await
        .unwrap();

    assert_eq!(runtime.surface.input.text, "add retries\nwith backoff");
    assert_eq!(
        runtime.surface.input.cursor,
        runtime.surface.input.text.len()
    );
    assert_eq!(runtime.surface.turns.restore_prompt, None);
    assert_eq!(runtime.surface.transcript_cursor, None);
    assert_eq!(runtime.surface.search_query, None);
    // The transcript is the daemon's one, plus the line that says what a
    // rewind does not do.
    let messages = &runtime.snapshot.transcript.messages;
    assert_eq!(messages.len(), 2);
    let note = format!("{:?}", messages[1].content);
    assert!(
        note.contains("Files and shell effects were not undone"),
        "{note}"
    );
    assert_eq!(
        runtime.snapshot.permission.current_mode.as_deref(),
        Some("plan")
    );
    assert_eq!(runtime.snapshot.usage.last_context_tokens, 120);
}

#[tokio::test]
async fn a_code_restore_names_the_way_back() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    let mut event = rewound(Vec::new());
    let ServerEvent::SessionRewound { code, .. } = &mut event else {
        unreachable!();
    };
    *code = Some(rb_ipc::CodeRestore {
        restored: vec!["src/main.rs".into()],
        removed: vec!["src/old.rs".into()],
        skipped: Vec::new(),
    });
    runtime.handle_server_event(event).await.unwrap();
    let last = runtime.snapshot.transcript.messages.last().unwrap();
    let text = format!("{:?}", last.content);
    assert!(
        text.contains("files restored: 1 restored, 1 removed, 0 skipped"),
        "{text}"
    );
    // A restore is the one cut with no snapshot of the state it leaves, so
    // the notice itself has to name the way back.
    assert!(
        text.contains("/redo puts the files back as they were"),
        "{text}"
    );
}

#[tokio::test]
async fn a_rewind_someone_else_made_leaves_the_input_box_alone() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.surface.input.text = "half typed".into();
    runtime.surface.input.cursor = 4;
    runtime
        .handle_server_event(rewound(Vec::new()))
        .await
        .unwrap();
    assert_eq!(runtime.surface.input.text, "half typed");
}

#[tokio::test]
async fn a_refused_rewind_forgets_the_prompt_and_says_why() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.surface.turns.restore_prompt = Some("prompt".into());
    runtime
        .handle_server_event(ServerEvent::HistoryRefused {
            session_id: "s-1".into(),
            op: HistoryOp::Rewind,
            reason: HistoryRefusal::TurnRunning,
            message: "a turn is running in this session.".into(),
        })
        .await
        .unwrap();
    assert_eq!(runtime.surface.turns.restore_prompt, None);
    let last = runtime.snapshot.transcript.messages.last().unwrap();
    let text = format!("{:?}", last.content);
    assert!(text.contains("Cannot rewind"), "{text}");
    assert!(text.contains("a turn is running"), "{text}");
}

#[tokio::test]
async fn a_fork_waits_for_its_copy_and_notes_the_prompt() {
    let (_dir, mut runtime, rx) = with_turns().await;
    ask(&mut runtime, fork(Some("m3"))).await;
    same(sent(rx).await, fork(Some("m3")));
    assert!(runtime.surface.turns.awaiting_fork);
    assert_eq!(
        runtime.surface.turns.restore_prompt.as_deref(),
        Some("fix the lexer")
    );
}

#[tokio::test]
async fn a_fork_of_the_whole_conversation_has_no_prompt_to_put_back() {
    let (_dir, mut runtime, rx) = with_turns().await;
    ask(&mut runtime, fork(None)).await;
    same(sent(rx).await, fork(None));
    assert!(runtime.surface.turns.awaiting_fork);
    assert_eq!(runtime.surface.turns.restore_prompt, None);
}

/// The fork is saved and not open. The client opens it, and the prompt of
/// the turn it was cut before is in the input box.
#[tokio::test]
async fn when_the_fork_is_made_the_client_opens_it() {
    let (link, mut daemon) = memory_link(TEST_BUILD);
    let mut runtime = make_runtime_with_client(link);
    runtime.surface.turns.awaiting_fork = true;
    runtime.surface.turns.restore_prompt = Some("try it differently".into());
    runtime.surface.input.text = "stale".into();

    let daemon_side = tokio::spawn(async move {
        let (id, request) = next_request(&mut daemon).await.expect("a request");
        let ClientRequest::OpenSession { resume, .. } = request else {
            panic!("expected OpenSession, got {request:?}");
        };
        assert_eq!(resume.as_deref(), Some("fork-1"));
        daemon.reply(
            id,
            vec![ServerEvent::SessionOpened {
                earlier: 0,
                session_id: "fork-1".into(),
                messages: vec![rb_ipc::TranscriptMessage::user_text("kept")],
                permission_mode: "regular".into(),
                mode_stamp: None,
                usage_total: Default::default(),
                last_context_tokens: 0,
                session_cost: None,
                working_dir: None,
                provider: None,
                model: None,
                reasoning_effort: None,
                context_window: None,
                config_paths: Vec::new(),
                plugins: None,
                project: None,
            }],
        );
        // The old session is left behind, which the client asks for.
        while let Some(_next) = next_request(&mut daemon).await {}
    });

    runtime
        .handle_server_event(ServerEvent::SessionForked {
            source_session_id: "s-1".into(),
            session_id: "fork-1".into(),
            message_count: 2,
        })
        .await
        .unwrap();

    assert_eq!(runtime.snapshot.session_id.as_deref(), Some("fork-1"));
    assert_eq!(runtime.surface.input.text, "try it differently");
    assert!(!runtime.surface.turns.awaiting_fork);
    daemon_side.abort();
}

/// A session this client opens after the first one loads the same
/// `--plugin-dir` plugins: a guard plugin must not drop out on a switch.
#[tokio::test]
async fn a_session_opened_later_loads_the_clients_plugin_directories() {
    let (link, mut daemon) = memory_link(TEST_BUILD);
    let mut runtime = make_runtime_with_client(link);
    runtime.plugin_dirs = vec!["/dev/guard".to_string()];
    runtime.surface.turns.awaiting_fork = true;

    let daemon_side = tokio::spawn(async move {
        let (id, request) = next_request(&mut daemon).await.expect("a request");
        let ClientRequest::OpenSession {
            plugin_dirs,
            trust_workspace,
            ..
        } = request
        else {
            panic!("expected OpenSession, got {request:?}");
        };
        assert_eq!(plugin_dirs, ["/dev/guard"]);
        assert!(!trust_workspace, "the TUI never trusts for the user");
        daemon.reply(
            id,
            vec![ServerEvent::SessionOpened {
                earlier: 0,
                session_id: "fork-1".into(),
                messages: Vec::new(),
                permission_mode: "regular".into(),
                mode_stamp: None,
                usage_total: Default::default(),
                last_context_tokens: 0,
                session_cost: None,
                working_dir: None,
                provider: None,
                model: None,
                reasoning_effort: None,
                context_window: None,
                config_paths: Vec::new(),
                plugins: None,
                project: None,
            }],
        );
        while let Some(_next) = next_request(&mut daemon).await {}
    });

    runtime
        .handle_server_event(ServerEvent::SessionForked {
            source_session_id: "s-1".into(),
            session_id: "fork-1".into(),
            message_count: 2,
        })
        .await
        .unwrap();
    assert_eq!(runtime.snapshot.session_id.as_deref(), Some("fork-1"));
    daemon_side.abort();
}

#[tokio::test]
async fn a_fork_nobody_here_asked_for_is_ignored() {
    let (_dir, mut runtime, rx) = make_runtime().await;
    runtime
        .handle_server_event(ServerEvent::SessionForked {
            source_session_id: "s-1".into(),
            session_id: "fork-1".into(),
            message_count: 2,
        })
        .await
        .unwrap();
    assert!(nothing_sent(rx).await);
    assert_eq!(runtime.snapshot.session_id.as_deref(), Some("s-1"));
}

/// The turn a user sent with a picture: the chip is in the prompt, the
/// picture is in the daemon's store.
fn picture_turn() -> TurnInfo {
    TurnInfo {
        images: vec![image_ref("Image #1")],
        ..turn(1, "[Image #1] why is this button misaligned?")
    }
}

async fn with_picture_turn() -> (
    tempfile::TempDir,
    TuiRuntime,
    std::sync::Arc<std::sync::Mutex<Vec<ClientRequest>>>,
) {
    let (dir, mut runtime, log) = make_runtime_logging().await;
    runtime.surface.mode = "insert".into();
    runtime
        .handle_server_event(ServerEvent::TurnList {
            session_id: "s-1".into(),
            revision: 7,
            turns: vec![picture_turn()],
            branches: Vec::new(),
            snapshot_refusal: None,
        })
        .await
        .unwrap();
    (dir, runtime, log)
}

/// A rewound prompt goes out again with its pictures, and a picture left in
/// the box does not take the place of one under the same chip.
#[tokio::test]
async fn a_rewound_prompt_comes_back_with_its_pictures() {
    let (_dir, mut runtime, log) = with_picture_turn().await;
    // A picture pasted and never sent, under the same number.
    runtime
        .surface
        .attachments
        .push(crate::runtime::Attachment {
            number: 1,
            image: ImageInput::Upload(ImagePayload {
                name: "Image #1".into(),
                media_type: "image/png".into(),
                data: "bGVmdG92ZXI=".into(),
            }),
        });
    ask(&mut runtime, rewind("m1")).await;
    assert!(matches!(
        logged(&log).await[0],
        ClientRequest::RewindSession { .. }
    ));

    runtime
        .handle_server_event(rewound(Vec::new()))
        .await
        .unwrap();
    assert_eq!(
        runtime.surface.input.text,
        "[Image #1] why is this button misaligned?"
    );
    assert_eq!(runtime.surface.attachments.len(), 1, "the leftover is gone");

    runtime
        .dispatch_action(UiAction::Input(InputAction::Submit))
        .await
        .unwrap();
    let requests = logged(&log).await;
    let ClientRequest::SubmitInput { images, .. } = &requests[1] else {
        panic!("{requests:?}");
    };
    assert_eq!(images, &[ImageInput::Stored(image_ref("Image #1"))]);
    let (text, ..) = submitted(&requests[1]);
    assert_eq!(text, "[Image #1] why is this button misaligned?");
}

#[tokio::test]
async fn a_forked_prompt_comes_back_with_its_pictures() {
    let (link, mut daemon) = memory_link(TEST_BUILD);
    let mut runtime = make_runtime_with_client(link);
    runtime.surface.turns.awaiting_fork = true;
    runtime.surface.turns.restore_prompt = Some("[Image #1] try it differently".into());
    runtime.surface.turns.restore_images = vec![image_ref("Image #1")];

    let daemon_side = tokio::spawn(async move {
        let (id, _request) = next_request(&mut daemon).await.expect("a request");
        daemon.reply(
            id,
            vec![ServerEvent::SessionOpened {
                earlier: 0,
                session_id: "fork-1".into(),
                messages: Vec::new(),
                permission_mode: "regular".into(),
                mode_stamp: None,
                usage_total: Default::default(),
                last_context_tokens: 0,
                session_cost: None,
                working_dir: None,
                provider: None,
                model: None,
                reasoning_effort: None,
                context_window: None,
                config_paths: Vec::new(),
                plugins: None,
                project: None,
            }],
        );
        while let Some(_next) = next_request(&mut daemon).await {}
    });

    runtime
        .handle_server_event(ServerEvent::SessionForked {
            source_session_id: "s-1".into(),
            session_id: "fork-1".into(),
            message_count: 0,
        })
        .await
        .unwrap();

    assert_eq!(runtime.surface.input.text, "[Image #1] try it differently");
    assert_eq!(runtime.surface.attachments.len(), 1);
    assert_eq!(
        runtime.surface.attachments[0].image,
        ImageInput::Stored(image_ref("Image #1"))
    );
    assert!(runtime.surface.turns.restore_images.is_empty());
    daemon_side.abort();
}

#[tokio::test]
async fn choosing_a_turn_keeps_its_pictures_until_the_daemon_answers_and_a_refusal_drops_them() {
    let (_dir, mut runtime, _log) = with_picture_turn().await;
    ask(&mut runtime, rewind("m1")).await;
    assert_eq!(runtime.surface.turns.restore_images.len(), 1);
    runtime
        .handle_server_event(ServerEvent::HistoryRefused {
            session_id: "s-1".into(),
            op: HistoryOp::Rewind,
            reason: HistoryRefusal::TurnRunning,
            message: "a turn is running in this session.".into(),
        })
        .await
        .unwrap();
    assert!(runtime.surface.turns.restore_images.is_empty());
}

// The connection stays attached to a session until told otherwise:
// switching sessions must say so. Detaching does not touch the jobs.
#[tokio::test]
async fn leaving_a_session_detaches_from_it() {
    let (_dir, mut runtime, rx) = make_runtime().await;
    runtime.leave_session(Some("s-old".into())).await.unwrap();
    let request = sent(rx).await;
    assert!(matches!(
        request,
        ClientRequest::DetachSession { session_id } if session_id == "s-old"
    ));
}

#[tokio::test]
async fn leaving_no_session_sends_nothing() {
    let (_dir, mut runtime, mut rx) = make_runtime().await;
    runtime.leave_session(None).await.unwrap();
    assert!(rx.try_recv().is_err());
}
