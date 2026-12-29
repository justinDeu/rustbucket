//! Typing slash commands: what Enter and Esc do with the completion popup,
//! what a command leaves in the transcript, and how a command that cannot
//! run says so.

use super::tests::{
    make_runtime, make_runtime_with_client, nothing_sent, test_client_disconnected,
};
use super::*;
use rb_client::view::PermissionModeView;

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn type_line(runtime: &mut TuiRuntime, text: &str) {
    runtime.surface.mode = "insert".into();
    runtime.surface.input.text = text.to_string();
    runtime.surface.input.cursor = text.len();
}

fn with_modes(runtime: &mut TuiRuntime) {
    runtime.snapshot.permission.modes = ["regular", "plan", "dangerous"]
        .iter()
        .map(|name| PermissionModeView {
            name: name.to_string(),
            label: name.to_string(),
            description: None,
        })
        .collect();
}

fn bind_mode_cycle(runtime: &mut TuiRuntime) {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("test.lua");
    std::fs::write(
        &config,
        r#"
        local function cycle(step)
          return function(ctx)
            local p = ctx.state.permission
            if #p.modes == 0 then
              return ctx.ipc.request('ListPermissionModes', {session_id=ctx.session_id})
            end
            local index = 1
            for i, mode in ipairs(p.modes) do
              if mode.name == p.current_mode then index = i end
            end
            local mode = p.modes[(index - 1 + step) % #p.modes + 1]
            return ctx.ipc.request('SetPermissionMode', {session_id=ctx.session_id, mode=mode.name})
          end
        end
        rb.ui.action.register('test.cycle_next', cycle(1))
        rb.ui.action.register('test.cycle_prev', cycle(-1))
        rb.ui.keymap.set('insert', '<Tab>', 'test.cycle_next')
        rb.ui.keymap.set('insert', '<S-BackTab>', 'test.cycle_prev')
    "#,
    )
    .unwrap();
    runtime.lua.run_test_file(&config).unwrap();
}

#[tokio::test]
async fn completion_first_tab_then_lua_mode_cycle_waits_for_ack() {
    for (code, modifiers, expected) in [
        (KeyCode::Tab, KeyModifiers::NONE, "plan"),
        (KeyCode::BackTab, KeyModifiers::SHIFT, "dangerous"),
    ] {
        let (_dir, mut runtime, rx) = make_runtime().await;
        with_modes(&mut runtime);
        runtime.snapshot.permission.current_mode = Some("regular".into());
        bind_mode_cycle(&mut runtime);
        type_line(&mut runtime, "/mo");
        let items = runtime.compute_autocomplete_matches();
        runtime
            .handle_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT))
            .await
            .unwrap();
        assert_eq!(runtime.surface.autocomplete_selected, items.len() - 1);
        runtime.handle_key(key(KeyCode::Tab)).await.unwrap();
        assert_eq!(
            runtime.surface.input.text.trim_end(),
            format!("/{}", items.last().unwrap())
        );
        type_line(&mut runtime, "/mode pl");
        runtime.handle_key(key(KeyCode::Tab)).await.unwrap();
        assert_eq!(runtime.surface.input.text, "/mode plan ");
        assert_eq!(
            runtime.snapshot.permission.current_mode.as_deref(),
            Some("regular")
        );
        type_line(&mut runtime, "draft");
        runtime
            .handle_key(KeyEvent::new(code, modifiers))
            .await
            .unwrap();
        assert!(
            matches!(tokio::time::timeout(Duration::from_secs(1), rx).await.expect("cycle request").unwrap(), ClientRequest::SetPermissionMode { mode, .. } if mode == expected)
        );
        assert_eq!(runtime.surface.input.text, "draft");
        assert_eq!(
            runtime.snapshot.permission.current_mode.as_deref(),
            Some("regular")
        );
        runtime
            .handle_server_event(ServerEvent::PermissionModeChanged {
                mode: expected.into(),
                session_id: Some("s-1".into()),
                mode_stamp: None,
            })
            .await
            .unwrap();
        assert_eq!(
            runtime.snapshot.permission.current_mode.as_deref(),
            Some(expected)
        );
    }
}

#[tokio::test]
async fn completion_does_not_submit_a_hidden_normal_or_approval_draft() {
    for mode in ["normal", "approval", "search"] {
        let (_dir, mut runtime, rx) = make_runtime().await;
        bind_mode_cycle(&mut runtime);
        type_line(&mut runtime, "/skills");
        runtime.surface.mode = mode.into();
        for code in [KeyCode::Tab, KeyCode::BackTab, KeyCode::Enter] {
            runtime.handle_key(key(code)).await.unwrap();
        }
        assert_eq!(runtime.surface.input.text, "/skills", "{mode}");
        assert!(nothing_sent(rx).await, "{mode}");
    }
}

#[tokio::test]
async fn active_approval_parks_a_lua_picker_and_takes_its_keys() {
    let (dir, mut runtime, rx) = make_runtime().await;
    let config = dir.path().join("approval-picker.lua");
    std::fs::write(
        &config,
        r#"
      rb.ui.picker.open({ title = "parked",
        items = { { label = "one" } }, on_select = function() end })
    "#,
    )
    .unwrap();
    runtime.lua.run_test_file(&config).unwrap();
    runtime.pump_ui_effects().await.unwrap();
    assert!(runtime.lua_overlay_open());
    runtime.surface.modal_stack.push("help".into());
    type_line(&mut runtime, "/skills");
    runtime.surface.mode = "approval".into();
    runtime
        .snapshot
        .approval
        .batch
        .push(crate::state::ApprovalRequestView {
            approval_id: "parked".into(),
            tool_name: "shell".into(),
            ..Default::default()
        });
    runtime.handle_key(key(KeyCode::Char('d'))).await.unwrap();
    assert!(runtime.surface.approval_expanded, "native approval key won");
    runtime.handle_key(key(KeyCode::Char('x'))).await.unwrap();
    assert_eq!(runtime.surface.input.text, "/skills");
    assert!(runtime.lua_overlay_open());
    let query = runtime
        .lua_ui
        .overlays
        .last()
        .map(|p| p.query.clone())
        .unwrap_or_default();
    assert_eq!(query, "", "a parked picker takes no key");
    assert!(nothing_sent(rx).await, "a parked picker cannot authorize");
}

/// Every system and user line in the transcript, as one text.
fn transcript_text(runtime: &TuiRuntime) -> String {
    runtime
        .snapshot
        .transcript
        .messages
        .iter()
        .map(|m| format!("{:?}: {:?}", m.role, m.content))
        .collect::<Vec<_>>()
        .join("\n")
}

fn user_lines(runtime: &TuiRuntime) -> usize {
    runtime
        .snapshot
        .transcript
        .messages
        .iter()
        .filter(|m| m.role == rb_ipc::Role::User)
        .count()
}

#[tokio::test]
async fn enter_runs_a_command_typed_in_full() {
    let (_dir, mut runtime, rx) = make_runtime().await;
    type_line(&mut runtime, "/skills");

    runtime.handle_key(key(KeyCode::Enter)).await.unwrap();

    let request = tokio::time::timeout(Duration::from_millis(200), rx)
        .await
        .expect("the command ran")
        .expect("request");
    assert!(
        matches!(request, ClientRequest::ListCommands { .. }),
        "{request:?}"
    );
    assert!(runtime.surface.input.text.is_empty());
}

#[tokio::test]
async fn a_name_that_prefixes_another_command_still_runs_on_enter() {
    // `/mode` is also the start of `/model`. The command typed in full leads
    // the popup, so Enter runs it instead of completing something else.
    let (_dir, mut runtime, rx) = make_runtime().await;
    type_line(&mut runtime, "/mode");

    let items = runtime.compute_autocomplete_matches();
    assert_eq!(items.first().map(String::as_str), Some("mode"), "{items:?}");
    runtime.handle_key(key(KeyCode::Enter)).await.unwrap();

    let request = tokio::time::timeout(Duration::from_millis(200), rx)
        .await
        .expect("the command ran")
        .expect("request");
    assert!(
        matches!(request, ClientRequest::ListPermissionModes { .. }),
        "{request:?}"
    );
}

#[tokio::test]
async fn a_command_typed_in_another_case_runs_on_enter() {
    // The popup ranks `/MODE` first as an exact match, so Enter has to run
    // it, as it does for an argument typed in another case.
    let (_dir, mut runtime, rx) = make_runtime().await;
    type_line(&mut runtime, "/MODE");

    runtime.handle_key(key(KeyCode::Enter)).await.unwrap();

    let request = tokio::time::timeout(Duration::from_millis(200), rx)
        .await
        .expect("the command ran")
        .expect("request");
    assert!(
        matches!(request, ClientRequest::ListPermissionModes { .. }),
        "{request:?}"
    );
}

#[tokio::test]
async fn enter_runs_a_command_whose_argument_is_typed_in_full() {
    // Regression: Enter on `/mode plan` only completed the argument and left
    // the line in the box, so the mode never changed.
    let (_dir, mut runtime, rx) = make_runtime().await;
    with_modes(&mut runtime);
    type_line(&mut runtime, "/mode plan");

    runtime.handle_key(key(KeyCode::Enter)).await.unwrap();

    let request = tokio::time::timeout(Duration::from_millis(200), rx)
        .await
        .expect("the command ran")
        .expect("request");
    match request {
        ClientRequest::SetPermissionMode { session_id, mode } => {
            assert_eq!(session_id, "s-1");
            assert_eq!(mode, "plan");
        }
        other => panic!("expected SetPermissionMode, got {other:?}"),
    }
    assert!(runtime.surface.input.text.is_empty());
}

#[tokio::test]
async fn an_argument_typed_in_another_case_is_sent_as_the_completion_spells_it() {
    let (_dir, mut runtime, rx) = make_runtime().await;
    with_modes(&mut runtime);
    type_line(&mut runtime, "/mode PLAN");

    runtime.handle_key(key(KeyCode::Enter)).await.unwrap();

    let request = tokio::time::timeout(Duration::from_millis(200), rx)
        .await
        .expect("the command ran")
        .expect("request");
    match request {
        ClientRequest::SetPermissionMode { mode, .. } => assert_eq!(mode, "plan"),
        other => panic!("expected SetPermissionMode, got {other:?}"),
    }
}

#[tokio::test]
async fn enter_on_a_partial_argument_completes_it_and_waits() {
    let (_dir, mut runtime, rx) = make_runtime().await;
    with_modes(&mut runtime);
    type_line(&mut runtime, "/mode pl");

    runtime.handle_key(key(KeyCode::Enter)).await.unwrap();

    assert_eq!(runtime.surface.input.text, "/mode plan ");
    assert!(nothing_sent(rx).await, "a completion sends nothing");
}

#[tokio::test]
async fn enter_runs_a_command_name_that_is_followed_by_a_space() {
    // `/mode ` opens the list of modes. Nothing was chosen from it, so Enter
    // runs `/mode` as typed instead of filling in the first mode.
    let (_dir, mut runtime, rx) = make_runtime().await;
    with_modes(&mut runtime);
    type_line(&mut runtime, "/mode ");
    assert!(!runtime.compute_autocomplete_items().is_empty());

    runtime.handle_key(key(KeyCode::Enter)).await.unwrap();

    let request = tokio::time::timeout(Duration::from_millis(200), rx)
        .await
        .expect("the command ran")
        .expect("request");
    assert!(
        matches!(request, ClientRequest::ListPermissionModes { .. }),
        "{request:?}"
    );
}

#[tokio::test]
async fn enter_after_the_arrow_keys_moved_the_highlight_takes_that_entry() {
    let (_dir, mut runtime, rx) = make_runtime().await;
    with_modes(&mut runtime);
    type_line(&mut runtime, "/mode ");
    let items = runtime.compute_autocomplete_matches();
    assert_eq!(items, ["dangerous", "plan", "regular"]);

    runtime.handle_key(key(KeyCode::Down)).await.unwrap();
    runtime.handle_key(key(KeyCode::Enter)).await.unwrap();

    assert_eq!(runtime.surface.input.text, "/mode plan ");
    assert!(nothing_sent(rx).await, "a completion sends nothing");
}

#[tokio::test]
async fn editing_after_the_arrow_keys_gives_enter_back_the_typed_line() {
    let (_dir, mut runtime, rx) = make_runtime().await;
    with_modes(&mut runtime);
    type_line(&mut runtime, "/mod");
    runtime.handle_key(key(KeyCode::Down)).await.unwrap();
    type_line(&mut runtime, "/mode");

    runtime.handle_key(key(KeyCode::Enter)).await.unwrap();

    let request = tokio::time::timeout(Duration::from_millis(200), rx)
        .await
        .expect("the command ran")
        .expect("request");
    assert!(
        matches!(request, ClientRequest::ListPermissionModes { .. }),
        "{request:?}"
    );
}

#[tokio::test]
async fn tab_takes_the_highlighted_entry_of_a_command_typed_in_full() {
    let (_dir, mut runtime, rx) = make_runtime().await;
    with_modes(&mut runtime);
    type_line(&mut runtime, "/mode");

    runtime.handle_key(key(KeyCode::Tab)).await.unwrap();

    assert_eq!(runtime.surface.input.text, "/mode ");
    assert!(nothing_sent(rx).await, "Tab only completes");
}

#[tokio::test]
async fn enter_on_a_command_with_a_required_argument_still_fills_it_in() {
    let (_dir, mut runtime, rx) = make_runtime().await;
    type_line(&mut runtime, "/rename");

    runtime.handle_key(key(KeyCode::Enter)).await.unwrap();

    assert_eq!(runtime.surface.input.text, "/rename ");
    assert!(nothing_sent(rx).await);
}

#[tokio::test]
async fn esc_closes_the_popup_and_enter_then_sends_the_text_as_typed() {
    let (_dir, mut runtime, rx) = make_runtime().await;
    type_line(&mut runtime, "/mo");
    assert!(!runtime.compute_autocomplete_items().is_empty());

    runtime.handle_key(key(KeyCode::Esc)).await.unwrap();

    assert!(runtime.compute_autocomplete_items().is_empty());
    assert_eq!(runtime.surface.input.text, "/mo", "the text is kept");
    assert_eq!(runtime.surface.mode, "insert", "Esc only closed the popup");

    // Enter does not complete: the line goes out as it is.
    runtime.handle_key(key(KeyCode::Enter)).await.unwrap();
    assert!(runtime.surface.input.text.is_empty());
    assert!(
        matches!(rx.await.unwrap(), ClientRequest::SubmitInput { content, .. } if content == "/mo")
    );
    assert!(!transcript_text(&runtime).contains("unknown command"));
}

#[tokio::test]
async fn typing_after_esc_opens_the_popup_again() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    type_line(&mut runtime, "/mo");
    runtime.handle_key(key(KeyCode::Esc)).await.unwrap();
    assert!(runtime.compute_autocomplete_items().is_empty());

    runtime.handle_key(key(KeyCode::Char('d'))).await.unwrap();

    assert_eq!(runtime.surface.input.text, "/mod");
    assert!(!runtime.compute_autocomplete_items().is_empty());
    // Another Esc closes it again, and a second one leaves insert mode.
    runtime.handle_key(key(KeyCode::Esc)).await.unwrap();
    assert!(runtime.compute_autocomplete_items().is_empty());
    assert_eq!(runtime.surface.mode, "insert");
    runtime.handle_key(key(KeyCode::Esc)).await.unwrap();
    assert_eq!(runtime.surface.mode, "normal");
}

#[tokio::test]
async fn words_after_a_command_that_takes_none_are_answered_and_never_sent() {
    let (_dir, mut runtime, rx) = make_runtime().await;
    type_line(&mut runtime, "/skills now please");

    runtime.handle_key(key(KeyCode::Enter)).await.unwrap();

    let text = transcript_text(&runtime);
    assert!(text.contains("/skills takes no arguments"), "{text}");
    assert!(text.contains("usage: /skills"), "{text}");
    assert_eq!(user_lines(&runtime), 0);
    // The line stays in the box, so nothing typed is lost.
    assert_eq!(runtime.surface.input.text, "/skills now please");
    assert!(nothing_sent(rx).await);
}

#[tokio::test]
async fn words_after_a_command_that_takes_none_do_not_queue_behind_a_turn() {
    let (_dir, mut runtime, rx) = make_runtime().await;
    type_line(&mut runtime, "/reload now");
    runtime.snapshot.transcript.streaming.text = "working".into();

    runtime.handle_key(key(KeyCode::Enter)).await.unwrap();

    assert!(runtime.surface.deferred_commands.is_empty());
    assert!(transcript_text(&runtime).contains("/reload takes no arguments"));
    assert!(nothing_sent(rx).await);
}

#[tokio::test]
async fn a_required_argument_left_out_is_answered_with_the_usage() {
    let (_dir, mut runtime, rx) = make_runtime().await;
    runtime
        .execute_command("/rename", "s-1".to_string())
        .await
        .unwrap();
    let text = transcript_text(&runtime);
    assert!(text.contains("/rename needs <title>"), "{text}");
    assert!(text.contains("usage: /rename <title>"), "{text}");
    assert!(nothing_sent(rx).await);
}

#[tokio::test]
async fn a_required_argument_answers_at_once_during_a_turn() {
    let (_dir, mut runtime, rx) = make_runtime().await;
    runtime.snapshot.transcript.streaming.text = "working".into();
    runtime.run_or_defer("/rename".to_string()).await.unwrap();
    assert!(runtime.surface.deferred_commands.is_empty());
    assert!(transcript_text(&runtime).contains("/rename needs <title>"));
    assert!(nothing_sent(rx).await);
}

#[tokio::test]
async fn the_last_argument_reaches_the_command_with_its_spacing() {
    let (_dir, mut runtime, rx) = make_runtime().await;
    runtime
        .execute_command("/rename  two   spaces  here ", "s-1".to_string())
        .await
        .unwrap();
    let request = tokio::time::timeout(Duration::from_millis(200), rx)
        .await
        .expect("the command ran")
        .expect("request");
    match request {
        ClientRequest::RenameSession { title, .. } => assert_eq!(title, "two   spaces  here"),
        other => panic!("expected RenameSession, got {other:?}"),
    }
}

#[tokio::test]
async fn slash_prefixed_paths_and_unknown_names_are_messages() {
    for input in [
        "/foo/bar/baz is a file that you should read then do X",
        "/foo/bar/baz",
        "/foobar",
    ] {
        let (_dir, mut runtime, rx) = make_runtime().await;
        type_line(&mut runtime, input);
        runtime.handle_key(key(KeyCode::Enter)).await.unwrap();
        assert!(
            matches!(rx.await.unwrap(), ClientRequest::SubmitInput { content, .. } if content == input)
        );
        assert!(!transcript_text(&runtime).contains("unknown command"));
    }
}

#[tokio::test]
async fn slash_prefixed_prose_is_kept_when_offline() {
    let (client, _lost) = test_client_disconnected().await;
    let mut runtime = make_runtime_with_client(client);
    runtime.snapshot.connection.phase = rb_client::reconnect::LinkPhase::GaveUp;
    let input = "/foo/bar/baz is a file to read";
    type_line(&mut runtime, input);
    runtime.handle_key(key(KeyCode::Enter)).await.unwrap();
    assert_eq!(runtime.surface.input.text, input);
    assert!(
        runtime
            .snapshot
            .daemon
            .status
            .contains("your message is kept")
    );
}

#[tokio::test]
async fn explicit_unknown_command_execution_has_error_styling_and_guidance() {
    let (_dir, mut runtime, rx) = make_runtime().await;
    runtime
        .execute_command("/not-a-command", "s-1".into())
        .await
        .unwrap();
    assert!(nothing_sent(rx).await);
    let text = transcript_text(&runtime);
    assert!(
        text.contains("error: unknown command: /not-a-command"),
        "{text}"
    );
    assert!(text.contains("Nothing was sent"), "{text}");
    assert!(text.contains("command palette"), "{text}");
}

#[tokio::test]
async fn an_unknown_explicit_command_binding_never_sends_chat() {
    for running in [false, true] {
        let (_dir, mut runtime, rx) = make_runtime().await;
        if running {
            runtime.snapshot.transcript.streaming.text = "working".into();
        }
        runtime
            .dispatch_action(UiAction::Command {
                line: "/missing-command".into(),
            })
            .await
            .unwrap();
        assert!(nothing_sent(rx).await);
        assert!(runtime.surface.deferred_commands.is_empty());
        assert!(transcript_text(&runtime).contains("error: unknown command: /missing-command"));
    }
}

#[tokio::test]
async fn a_command_with_declared_arguments_keeps_taking_them() {
    let (_dir, mut runtime, rx) = make_runtime().await;
    super::tests::register_compact(&mut runtime).await;
    type_line(&mut runtime, "/compact keep the tests");

    runtime.handle_key(key(KeyCode::Enter)).await.unwrap();

    let request = tokio::time::timeout(Duration::from_millis(200), rx)
        .await
        .expect("the command ran")
        .expect("request");
    match request {
        ClientRequest::RunCommand { name, args, .. } => {
            assert_eq!(name, "compact");
            assert_eq!(args, "keep the tests");
        }
        other => panic!("expected RunCommand, got {other:?}"),
    }
}

/// Regression: a command of the daemon that declares no arguments was
/// refused with "takes no arguments", though it reads the words after its
/// name itself (`ctx.raw`, `$ARGUMENTS`).
#[tokio::test]
async fn a_daemon_command_with_no_declared_arguments_takes_the_words_typed_after_it() {
    use rb_ipc::{CommandInfo, CommandKind, ServerEvent};
    let (_dir, mut runtime, rx) = make_runtime().await;
    runtime
        .handle_server_event(ServerEvent::CommandList {
            session_id: "s-1".into(),
            commands: vec![CommandInfo {
                name: "ctest".into(),
                short: None,
                description: "Say pong".into(),
                kind: CommandKind::Plugin,
                owner: "user".into(),
                args: Vec::new(),
                arg_hint: None,
                aliases: Vec::new(),
                hidden: false,
            }],
        })
        .await
        .unwrap();
    type_line(&mut runtime, "/ctest some words");

    runtime.handle_key(key(KeyCode::Enter)).await.unwrap();

    let request = tokio::time::timeout(Duration::from_millis(200), rx)
        .await
        .expect("the command ran")
        .expect("request");
    match request {
        ClientRequest::RunCommand { name, args, .. } => {
            assert_eq!(name, "ctest");
            assert_eq!(args, "some words");
        }
        other => panic!("expected RunCommand, got {other:?}"),
    }
    assert!(!transcript_text(&runtime).contains("takes no arguments"));
}

#[tokio::test]
async fn commands_that_act_on_the_ui_leave_no_user_line() {
    // Regression: `/help`, `/rewind`, `/mode` and the rest left their text
    // in the transcript as a message the user had sent.
    for line in [
        "/help",
        "/rewind",
        "/mode",
        "/mode plan",
        "/theme",
        "/skills",
    ] {
        let (_dir, mut runtime, _rx) = make_runtime().await;
        with_modes(&mut runtime);
        runtime
            .execute_command(line, "s-1".to_string())
            .await
            .unwrap();
        assert_eq!(
            user_lines(&runtime),
            0,
            "{line} left a user line: {}",
            transcript_text(&runtime)
        );
    }
}

#[tokio::test]
async fn a_mode_switch_the_daemon_refuses_says_so_in_the_transcript() {
    let (_dir, mut runtime, _rx) = make_runtime().await;

    runtime
        .handle_server_event(ServerEvent::Error {
            message: "unknown permission mode: nope".to_string(),
            code: None,
        })
        .await
        .unwrap();

    let text = transcript_text(&runtime);
    assert!(text.contains("unknown permission mode: nope"), "{text}");
    assert!(
        runtime.snapshot.daemon.status.contains("error"),
        "{}",
        runtime.snapshot.daemon.status
    );
}

#[tokio::test]
async fn a_command_that_cannot_reach_the_daemon_says_so() {
    // Regression: the send failed, the key handler logged it, and the screen
    // showed nothing, so `/mode plan` looked as if it had run.
    let (client, _lost) = test_client_disconnected().await;
    let mut runtime = make_runtime_with_client(client);
    with_modes(&mut runtime);

    runtime
        .execute_command("/mode plan", "s-1".to_string())
        .await
        .unwrap();

    let text = transcript_text(&runtime);
    assert!(text.contains("the daemon was not reached"), "{text}");
}

/// A runtime whose roster has one Lua command of a plugin, and the daemon's
/// end of its link.
async fn runtime_with_waiting_command() -> (TuiRuntime, rb_client::link::MemoryDaemon) {
    use rb_ipc::{CommandInfo, CommandKind, ServerEvent};
    let (link, daemon) = rb_client::link::memory_link(super::tests::TEST_BUILD);
    let mut runtime = make_runtime_with_client(link);
    runtime
        .handle_server_event(ServerEvent::CommandList {
            session_id: "s-1".into(),
            commands: vec![CommandInfo {
                name: "kit:wait".into(),
                short: Some("wait".into()),
                description: "Waits for the cancel".into(),
                kind: CommandKind::Plugin,
                owner: "plugin:kit".into(),
                args: Vec::new(),
                arg_hint: None,
                aliases: Vec::new(),
                hidden: false,
            }],
        })
        .await
        .unwrap();
    (runtime, daemon)
}

async fn next_request(daemon: &mut rb_client::link::MemoryDaemon) -> ClientRequest {
    tokio::time::timeout(Duration::from_secs(1), daemon.next_request())
        .await
        .expect("a request")
        .expect("the daemon is up")
        .1
}

/// Regression: only a skill marked the session busy, so a Lua command that
/// waits showed no spinner and Esc never reached `CancelTurn`, while the
/// daemon held the turn slot and queued whatever the user typed.
#[tokio::test]
async fn esc_cancels_a_lua_command_that_is_running() {
    let (mut runtime, mut daemon) = runtime_with_waiting_command().await;
    assert!(!runtime.is_agent_running());

    runtime
        .execute_command("/kit:wait", "s-1".to_string())
        .await
        .unwrap();

    assert!(matches!(
        next_request(&mut daemon).await,
        ClientRequest::RunCommand { ref name, .. } if name == "kit:wait"
    ));
    assert!(runtime.is_agent_running(), "a spinner shows while it runs");
    assert!(runtime.surface.waiting_since.is_some());

    runtime.handle_key(key(KeyCode::Esc)).await.unwrap();

    assert!(matches!(
        next_request(&mut daemon).await,
        ClientRequest::InterruptForQueue { ref session_id, .. } if session_id == "s-1"
    ));
}

#[tokio::test]
async fn a_command_that_ends_without_a_turn_clears_the_busy_state() {
    use rb_ipc::ServerEvent;
    let (mut runtime, mut daemon) = runtime_with_waiting_command().await;
    runtime
        .execute_command("/kit:wait", "s-1".to_string())
        .await
        .unwrap();
    next_request(&mut daemon).await;
    assert!(runtime.is_agent_running());

    runtime
        .handle_server_event(ServerEvent::CommandDone {
            session_id: "s-1".into(),
            command: "kit:wait".into(),
            turn: false,
        })
        .await
        .unwrap();

    assert!(!runtime.is_agent_running());
    assert_eq!(runtime.snapshot.daemon.status, "ready");
}

#[tokio::test]
async fn an_automatic_turn_queues_commands_before_the_provider_replies() {
    use rb_ipc::ServerEvent;
    let (mut runtime, mut daemon) = runtime_with_waiting_command().await;
    runtime
        .handle_server_event(ServerEvent::MessageInjected {
            message_index: 1,
            key: "goal".into(),
            source: "plugin:goal".into(),
            note_kind: "goal".into(),
            attach: None,
            lifetime: Default::default(),
            bytes: 11,
        })
        .await
        .unwrap();
    assert!(runtime.is_agent_running());
    runtime.run_or_defer("/kit:wait".into()).await.unwrap();
    assert_eq!(runtime.surface.deferred_commands, ["/kit:wait"]);
    runtime
        .handle_server_event(ServerEvent::TurnReady {
            session_id: "s-1".into(),
        })
        .await
        .unwrap();
    assert!(runtime.surface.deferred_commands.is_empty());
    assert!(matches!(
        next_request(&mut daemon).await,
        ClientRequest::RunCommand { ref name, .. } if name == "kit:wait"
    ));
}

#[tokio::test]
async fn a_command_that_starts_a_turn_stays_busy_until_the_turn_speaks() {
    use rb_ipc::ServerEvent;
    let (mut runtime, mut daemon) = runtime_with_waiting_command().await;
    runtime
        .execute_command("/kit:wait", "s-1".to_string())
        .await
        .unwrap();
    next_request(&mut daemon).await;

    runtime
        .handle_server_event(ServerEvent::CommandDone {
            session_id: "s-1".into(),
            command: "kit:wait".into(),
            turn: true,
        })
        .await
        .unwrap();
    assert!(
        runtime.is_agent_running(),
        "its turn has not begun to speak"
    );

    runtime
        .handle_server_event(ServerEvent::AssistantTextDelta { text: "hi".into() })
        .await
        .unwrap();
    assert!(runtime.is_agent_running(), "the turn streams");
    assert!(runtime.surface.waiting_since.is_none());
}

#[tokio::test]
async fn a_command_that_fails_clears_the_busy_state() {
    use rb_ipc::ServerEvent;
    let (mut runtime, mut daemon) = runtime_with_waiting_command().await;
    runtime
        .execute_command("/kit:wait", "s-1".to_string())
        .await
        .unwrap();
    next_request(&mut daemon).await;

    runtime
        .handle_server_event(ServerEvent::Error {
            message: "kit:wait: the command was cancelled".into(),
            code: None,
        })
        .await
        .unwrap();

    assert!(!runtime.is_agent_running());
}

/// Regression: the popup widened itself to fit the longest command name and
/// hint, past the right edge of a narrow terminal, and the draw panicked.
#[tokio::test]
async fn the_completion_popup_stays_inside_a_narrow_terminal() {
    use ratatui::backend::TestBackend;
    for width in [59, 30, 12, 3] {
        let (_dir, mut runtime, _rx) = make_runtime().await;
        type_line(&mut runtime, "/");
        assert!(!runtime.compute_autocomplete_items().is_empty());
        let mut terminal = ratatui::Terminal::new(TestBackend::new(width, 27)).unwrap();

        terminal
            .draw(|f| runtime.draw(f).expect("draw ok"))
            .unwrap();
    }
}

/// The rows a draw leaves on a terminal of `width` columns.
fn screen_rows(runtime: &mut TuiRuntime, width: u16) -> Vec<String> {
    use ratatui::backend::TestBackend;
    let mut terminal = ratatui::Terminal::new(TestBackend::new(width, 27)).unwrap();
    terminal
        .draw(|f| runtime.draw(f).expect("draw ok"))
        .unwrap();
    let buffer = terminal.backend().buffer();
    (0..buffer.area.height)
        .map(|y| {
            (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol())
                .collect()
        })
        .collect()
}

async fn list_commands(runtime: &mut TuiRuntime, commands: &[(&str, Option<&str>, &str)]) {
    use rb_ipc::{CommandInfo, CommandKind, ServerEvent};
    runtime
        .handle_server_event(ServerEvent::CommandList {
            session_id: "s-1".into(),
            commands: commands
                .iter()
                .map(|(name, hint, description)| CommandInfo {
                    name: name.to_string(),
                    short: None,
                    description: description.to_string(),
                    kind: CommandKind::Plugin,
                    owner: "user".into(),
                    args: Vec::new(),
                    arg_hint: hint.map(str::to_string),
                    aliases: Vec::new(),
                    hidden: false,
                })
                .collect(),
        })
        .await
        .unwrap();
}

/// A cramped popup gives up its columns in order — kind, description, then
/// hint width — and a cut column says so with an ellipsis, so one long hint
/// costs the other columns, not the names.
#[tokio::test]
async fn a_narrow_popup_drops_the_kind_column_and_cuts_the_descriptions() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    list_commands(
        &mut runtime,
        &[
            (
                "zdictate",
                Some("[on|off|setup|doctor|model <name>|refine on|off]"),
                "Voice dictation",
            ),
            ("zpong", Some("[word]"), "Say pong"),
        ],
    )
    .await;
    type_line(&mut runtime, "/z");

    let rows = screen_rows(&mut runtime, 59);

    let row = |name: &str| {
        rows.iter()
            .find(|r| r.contains(name))
            .unwrap_or_else(|| panic!("no {name} row in {rows:#?}"))
    };
    let pong = row("zpong");
    assert!(pong.contains("/  zpong     [word]"), "{rows:#?}");
    assert!(!pong.contains("Say pong"), "{rows:#?}");
    assert!(!pong.contains("command"), "kind column left out: {rows:#?}");
    let long = row("zdictate").trim_end();
    assert!(
        long.ends_with("\u{2026}\u{2502}"),
        "hint cut short: {long:?}"
    );
    assert!(!long.contains("Voice dictation"), "{long:?}");
}

#[tokio::test]
async fn a_wide_terminal_shows_hints_and_descriptions_whole() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    list_commands(
        &mut runtime,
        &[
            (
                "zdictate",
                Some("[on|off|setup|doctor|model <name>|refine on|off]"),
                "Voice dictation",
            ),
            ("zpong", Some("[word]"), "Say pong"),
        ],
    )
    .await;
    type_line(&mut runtime, "/z");

    let rows = screen_rows(&mut runtime, 120);

    let long = rows.iter().find(|r| r.contains("zdictate")).unwrap();
    assert!(
        long.contains("refine on|off]  Voice dictation"),
        "{rows:#?}"
    );
    assert!(long.contains("command"), "{rows:#?}");
    let short = rows.iter().find(|r| r.contains("zpong")).unwrap();
    assert_eq!(
        short.find("Say pong").map(|at| short[..at].chars().count()),
        long.find("Voice dictation")
            .map(|at| long[..at].chars().count()),
        "descriptions align: {rows:#?}"
    );
}

/// The selected row's background spans the whole inner row width — marker,
/// name, gap, description and the space after it — like a kit List, instead
/// of covering the name column and stopping where the description starts.
#[tokio::test]
async fn the_selected_completion_rows_background_spans_the_row() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    let active = |runtime: &TuiRuntime, group: &str| {
        runtime
            .lua
            .registries
            .themes
            .lock()
            .unwrap()
            .to_ratatui_style(group)
    };
    list_commands(
        &mut runtime,
        &[
            // The second description widens the popup, so the selected row
            // ends in space no span covers.
            ("zfirst", None, "Show this"),
            ("zsecond", None, "Show every command the daemon knows about"),
        ],
    )
    .await;
    type_line(&mut runtime, "/z");
    assert_eq!(runtime.surface.autocomplete_selected, 0);

    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 27)).unwrap();
    let (_, observed) = super::inspection::observe(|| {
        terminal
            .draw(|f| runtime.draw(f).expect("draw ok"))
            .unwrap()
    });
    let buffer = terminal.backend().buffer().clone();
    let popup = observed
        .regions
        .iter()
        .find(|r| r.id == "autocomplete")
        .expect("the popup draws");
    let inner = ratatui::layout::Rect {
        x: popup.x + 1,
        y: popup.y + 1,
        width: popup.width.saturating_sub(2),
        height: popup.height.saturating_sub(2),
    };
    assert!(inner.width > 0 && inner.height >= 2, "popup {popup:?}");

    let selected_bg = active(&runtime, "ui.autocomplete.selected")
        .bg
        .expect("the selected row sets a background");
    let row = |buffer: &ratatui::buffer::Buffer, y: u16| {
        (inner.x..inner.right())
            .map(|x| buffer[(x, y)].symbol())
            .collect::<String>()
    };
    let selected = row(&buffer, inner.y);
    assert!(selected.contains("Show this"), "{selected:?}");
    for x in inner.x..inner.right() {
        assert_eq!(
            buffer[(x, inner.y)].bg,
            selected_bg,
            "column {} of the selected row {:?}",
            x - inner.x,
            selected
        );
    }
    // The description keeps its own color on that background.
    let at = inner.x + selected.find("Show this").unwrap() as u16;
    assert_eq!(
        Some(buffer[(at, inner.y)].fg),
        active(&runtime, "ui.autocomplete.selected.description").fg
    );

    // The row below is not selected: it stands on the popup's own fill, the
    // `ui.normal` background the kit windows paint.
    let other = row(&buffer, inner.y + 1);
    assert!(other.contains("Show every"), "{other:?}");
    for x in inner.x..inner.right() {
        assert_eq!(
            buffer[(x, inner.y + 1)].bg,
            active(&runtime, "ui.normal")
                .bg
                .expect("the window sets a background"),
            "column {} of the row below {:?}",
            x - inner.x,
            other
        );
    }

    // Every bundled theme reads well: each paints its selected row, and the
    // description styles that set no background inherit it.
    let ids: Vec<String> = {
        let themes = runtime.lua.registries.themes.lock().unwrap();
        themes.theme_ids().map(str::to_string).collect()
    };
    for id in ids {
        let selected_bg = {
            let mut themes = runtime.lua.registries.themes.lock().unwrap();
            themes.set_active(&id).unwrap();
            themes.to_ratatui_style("ui.autocomplete.selected").bg
        };
        let Some(selected_bg) = selected_bg else {
            panic!("{id}: ui.autocomplete.selected sets no background");
        };
        terminal
            .draw(|f| runtime.draw(f).expect("draw ok"))
            .unwrap();
        let buffer = terminal.backend().buffer().clone();
        let selected = row(&buffer, inner.y);
        for x in inner.x..inner.right() {
            assert_eq!(
                buffer[(x, inner.y)].bg,
                selected_bg,
                "{id}, column {} of {:?}",
                x - inner.x,
                selected
            );
        }
    }
}

/// Regression: a description was cut at a byte offset, which panics inside a
/// character that takes more than one byte.
#[tokio::test]
async fn a_description_is_cut_by_columns_not_bytes() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    list_commands(
        &mut runtime,
        &[
            ("zwide", None, &"\u{65e5}\u{672c}\u{8a9e}".repeat(20)),
            ("zaccent", None, &"\u{e9}".repeat(80)),
        ],
    )
    .await;
    type_line(&mut runtime, "/z");

    for width in [80, 59, 40, 30, 20] {
        let rows = screen_rows(&mut runtime, width);
        for name in ["zwide", "zaccent"] {
            let row = rows.iter().find(|r| r.contains(name)).unwrap().trim_end();
            let inside = row
                .strip_suffix('\u{2502}')
                .unwrap_or_else(|| panic!("at {width}, no border: {row:?}"));
            if width >= 40 {
                // The cut ends at the border. A wide character that does not
                // fit the last column leaves it blank.
                let text = inside.trim_end();
                assert!(text.ends_with('\u{2026}'), "at {width}: {row:?}");
                assert!(
                    inside.chars().count() - text.chars().count() <= 1,
                    "at {width}: {row:?}"
                );
            }
        }
    }
}

/// Regression: a cut summed widths per character, so a hint of hearts with
/// emoji selectors ran twice as wide as its budget and lost its ellipsis at
/// the border.
#[tokio::test]
async fn a_hint_of_emoji_sequences_is_cut_inside_the_border() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    list_commands(
        &mut runtime,
        &[
            ("zheart", Some(&"\u{2764}\u{fe0f}".repeat(40)), "Send love"),
            ("zpong", Some("[word]"), "Say pong"),
        ],
    )
    .await;
    type_line(&mut runtime, "/z");

    let rows = screen_rows(&mut runtime, 30);

    let row = rows.iter().find(|r| r.contains("zheart")).unwrap();
    let cells: Vec<char> = row.trim_end().chars().collect();
    assert_eq!(cells.last(), Some(&'\u{2502}'), "{row:?}");
    // A heart with its selector takes two cells, so the hint keeps eight
    // of them and the ellipsis; a ninth heart would overflow the budget.
    let heart = "\u{2764}\u{fe0f}";
    assert_eq!(row.matches(heart).count(), 8, "{row:?}");
    // The ellipsis follows the last heart's filler cell.
    assert!(
        row.contains(&format!("{heart} \u{2026}")),
        "cut says so: {row:?}"
    );
}

/// Regression: a tab or a line break in a description took a cell the
/// layout had not counted, so the row lost its last character.
#[tokio::test]
async fn control_characters_in_a_row_are_flattened_before_it_is_measured() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    list_commands(
        &mut runtime,
        &[
            ("zrun", Some("[a\tb]"), "Run\tit\nnow"),
            ("zpong", None, "Say pong"),
        ],
    )
    .await;
    type_line(&mut runtime, "/z");

    let rows = screen_rows(&mut runtime, 80);

    let row = rows.iter().find(|r| r.contains("zrun")).unwrap();
    assert!(row.contains("/  zrun   [a b]"), "{row:?}");
    assert!(row.contains("Run it now"), "{row:?}");
    assert!(!row.contains('\u{2026}'), "nothing needed cutting: {row:?}");
}

/// A description with too little room to say anything is left out, not
/// reduced to a lone ellipsis.
#[tokio::test]
async fn a_description_with_no_room_is_left_out() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    list_commands(
        &mut runtime,
        &[("zlongcommandname", None, "Describes the command")],
    )
    .await;
    type_line(&mut runtime, "/z");
    let row_at = |runtime: &mut TuiRuntime, width: u16| {
        screen_rows(runtime, width)
            .into_iter()
            .find(|r| r.contains("zlongcommandname"))
            .unwrap()
    };

    // The icon column, a gap, sixteen columns of name and a 2 column gap:
    // at 28 five cells are left for "Desc\u{2026}".
    let row = row_at(&mut runtime, 28);
    assert!(
        row.contains("/  zlongcommandname  Desc\u{2026}\u{2502}"),
        "{row:?}"
    );

    // At 26 three would be left, too few, and the description is left out.
    let row = row_at(&mut runtime, 26);
    assert!(row.contains("/  zlongcommandname     \u{2502}"), "{row:?}");
}

/// A short query lists the names it begins first: `/th` is `/theme` before
/// `/effort`, which only has the alias `think`.
#[tokio::test]
async fn a_short_query_ranks_the_name_it_begins_first() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    type_line(&mut runtime, "/th");
    let items = runtime.compute_autocomplete_items();
    let names: Vec<&str> = items.iter().map(|item| item.value.as_str()).collect();
    let position = |name: &str| names.iter().position(|n| *n == name);
    let theme = position("theme").expect("theme is offered");
    if let Some(effort) = position("effort") {
        assert!(theme < effort, "{names:?}");
    }
    assert_eq!(names[0], "theme");
}

/// `/reconnect` is for a dropped link: the `/` list leaves it out while
/// connected and offers it once the link is down.
#[tokio::test]
async fn reconnect_is_offered_only_while_the_link_is_down() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    type_line(&mut runtime, "/recon");
    assert!(
        runtime
            .compute_autocomplete_items()
            .iter()
            .all(|item| item.value != "reconnect")
    );
    runtime.snapshot.connection.phase = rb_client::reconnect::LinkPhase::GaveUp;
    assert!(
        runtime
            .compute_autocomplete_items()
            .iter()
            .any(|item| item.value == "reconnect")
    );
}

/// What the screen shows once the effects Lua asked for are taken up: a
/// picker or a question is a window, so it is found by what it draws.
async fn screen_text(runtime: &mut TuiRuntime) -> String {
    runtime.pump_ui_effects().await.unwrap();
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 30)).unwrap();
    terminal
        .draw(|frame| runtime.draw(frame).expect("draw ok"))
        .unwrap();
    let buffer = terminal.backend().buffer().clone();
    (0..buffer.area.height)
        .map(|y| {
            (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol().to_string())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

// The completion popup's keys. Tab completes the highlighted row. Enter
// completes it only after the highlight was moved or on a partial word, and
// runs the line as typed where an argument is due and nothing is typed of it.

#[tokio::test]
async fn enter_after_a_command_and_a_space_opens_its_picker_and_picks_no_value() {
    // `/theme ` lists the themes, and Enter used to be taken for a choice.
    let (_dir, mut runtime, rx) = make_runtime().await;
    type_line(&mut runtime, "/theme ");
    assert!(!runtime.compute_autocomplete_items().is_empty());

    runtime.handle_key(key(KeyCode::Enter)).await.unwrap();

    assert!(runtime.surface.input.text.is_empty(), "the line ran");
    let shown = screen_text(&mut runtime).await;
    assert!(shown.contains("Theme"), "the theme picker is open: {shown}");
    assert!(nothing_sent(rx).await);
}

#[tokio::test]
async fn an_arrow_then_enter_takes_the_highlighted_theme() {
    let (_dir, mut runtime, rx) = make_runtime().await;
    type_line(&mut runtime, "/theme ");
    let items = runtime.compute_autocomplete_matches();

    runtime.handle_key(key(KeyCode::Down)).await.unwrap();
    runtime.handle_key(key(KeyCode::Enter)).await.unwrap();

    assert_eq!(runtime.surface.input.text, format!("/theme {} ", items[1]));
    assert!(!screen_text(&mut runtime).await.contains("Theme"));
    assert!(nothing_sent(rx).await, "a completion sends nothing");
}

#[tokio::test]
async fn tab_takes_the_first_theme_and_never_runs_the_line() {
    let (_dir, mut runtime, rx) = make_runtime().await;
    type_line(&mut runtime, "/theme ");
    let items = runtime.compute_autocomplete_matches();

    runtime.handle_key(key(KeyCode::Tab)).await.unwrap();

    assert_eq!(runtime.surface.input.text, format!("/theme {} ", items[0]));
    assert!(!screen_text(&mut runtime).await.contains("Theme"));
    assert!(nothing_sent(rx).await);
}

#[tokio::test]
async fn esc_closes_the_argument_popup_and_keeps_the_line() {
    let (_dir, mut runtime, rx) = make_runtime().await;
    type_line(&mut runtime, "/theme ");

    runtime.handle_key(key(KeyCode::Esc)).await.unwrap();

    assert!(runtime.compute_autocomplete_items().is_empty());
    assert_eq!(runtime.surface.input.text, "/theme ");
    assert_eq!(runtime.surface.mode, "insert");
    assert!(nothing_sent(rx).await);
}

#[tokio::test]
async fn enter_on_a_theme_typed_in_full_runs_it_without_replacing_it() {
    let (_dir, mut runtime, rx) = make_runtime().await;
    let first = {
        type_line(&mut runtime, "/theme ");
        runtime.compute_autocomplete_matches().remove(0)
    };
    type_line(&mut runtime, &format!("/theme {first}"));

    runtime.handle_key(key(KeyCode::Enter)).await.unwrap();

    assert!(runtime.surface.input.text.is_empty(), "the line ran");
    let shown = screen_text(&mut runtime).await;
    assert!(
        shown.contains(&format!("Theme set to {first}")),
        "the named theme was set, with no picker: {shown}"
    );
    // The one request is the save of the choice.
    let sent = tokio::time::timeout(Duration::from_secs(5), rx)
        .await
        .expect("a request")
        .expect("sent");
    assert!(
        matches!(&sent, ClientRequest::SetSettings { changes, .. } if changes[0].path == "themes.default"),
        "{sent:?}"
    );
}

/// A command of the UI with two arguments that both complete, the first of
/// them required.
fn register_pick(runtime: &mut TuiRuntime) {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("pick.lua");
    std::fs::write(
        &config,
        r#"
        rb.ui.command.register("pick", {
          description = "Two arguments",
          during_turn = "run",
          args = {
            { name = "first", required = true, complete = { "alpha", "beta" } },
            { name = "second", required = true, complete = { "one", "two" } },
          },
          run = function(ctx) return ctx.ipc.request("RenameSession", {
            session_id = ctx.session_id, title = table.concat(ctx.args, " ") }) end,
        })
    "#,
    )
    .unwrap();
    runtime.lua.run_test_file(&config).unwrap();
}

#[tokio::test]
async fn enter_where_a_required_argument_is_due_fills_in_no_value() {
    let (_dir, mut runtime, rx) = make_runtime().await;
    register_pick(&mut runtime);
    type_line(&mut runtime, "/pick ");
    assert_eq!(
        runtime.compute_autocomplete_matches(),
        ["alpha", "beta"],
        "the popup lists the values"
    );

    runtime.handle_key(key(KeyCode::Enter)).await.unwrap();

    assert_ne!(runtime.surface.input.text, "/pick alpha ");
    let text = transcript_text(&runtime);
    let shown = screen_text(&mut runtime).await;
    assert!(
        shown.contains("beta") || text.contains("/pick needs <first>"),
        "the command answers: {text}{shown}"
    );
    assert!(nothing_sent(rx).await);
}

#[tokio::test]
async fn enter_at_a_later_argument_with_nothing_typed_runs_the_line_as_typed() {
    let (_dir, mut runtime, rx) = make_runtime().await;
    register_pick(&mut runtime);
    type_line(&mut runtime, "/pick alpha ");
    assert_eq!(runtime.compute_autocomplete_matches(), ["one", "two"]);

    runtime.handle_key(key(KeyCode::Enter)).await.unwrap();

    assert_ne!(runtime.surface.input.text, "/pick alpha one ");
    let text = transcript_text(&runtime);
    let shown = screen_text(&mut runtime).await;
    assert!(
        shown.contains("two") || text.contains("/pick needs <second>"),
        "the command answers: {text}{shown}"
    );
    assert!(nothing_sent(rx).await);
}

#[tokio::test]
async fn a_partial_later_argument_still_completes_on_enter() {
    let (_dir, mut runtime, rx) = make_runtime().await;
    register_pick(&mut runtime);
    type_line(&mut runtime, "/pick alpha tw");

    runtime.handle_key(key(KeyCode::Enter)).await.unwrap();

    assert_eq!(runtime.surface.input.text, "/pick alpha two ");
    assert!(nothing_sent(rx).await);
}

// What a command does when it is typed while a turn runs.

fn busy(runtime: &mut TuiRuntime) {
    runtime.snapshot.transcript.streaming.text = "working".into();
}

#[tokio::test]
async fn commands_that_need_no_turn_run_at_once_during_one() {
    for (line, want) in [
        ("/reload", "ReloadPermissions"),
        ("/skills", "ListCommands"),
        ("/effort high", "SetReasoningEffort"),
        ("/model some-model", "SetModel"),
        ("/mcp", "McpStatus"),
    ] {
        let (_dir, mut runtime, rx) = make_runtime().await;
        busy(&mut runtime);
        runtime.run_or_defer(line.to_string()).await.unwrap();
        assert!(
            runtime.surface.deferred_commands.is_empty(),
            "{line} was held back"
        );
        let request = tokio::time::timeout(Duration::from_millis(200), rx)
            .await
            .unwrap_or_else(|_| panic!("{line} sent nothing"))
            .expect("request");
        assert!(
            format!("{request:?}").starts_with(want),
            "{line}: {request:?}"
        );
    }
}

#[tokio::test]
async fn trust_asks_its_question_at_once_during_a_turn() {
    let (_dir, mut runtime, rx) = make_runtime().await;
    busy(&mut runtime);

    runtime.run_or_defer("/trust".to_string()).await.unwrap();

    assert!(runtime.surface.deferred_commands.is_empty());
    let shown = screen_text(&mut runtime).await;
    assert!(
        shown.contains("Trust this workspace"),
        "the question is on screen: {shown}"
    );
    assert!(
        nothing_sent(rx).await,
        "nothing is trusted before the answer"
    );
}

#[tokio::test]
async fn commands_that_need_the_session_wait_for_the_turn() {
    use rb_ipc::{CommandInfo, CommandKind};
    let (_dir, mut runtime, rx) = make_runtime().await;
    runtime
        .handle_server_event(ServerEvent::CommandList {
            session_id: "s-1".into(),
            commands: vec![
                CommandInfo {
                    name: "compact".into(),
                    short: None,
                    description: "Summarize".into(),
                    kind: CommandKind::Builtin,
                    owner: "core".into(),
                    args: Vec::new(),
                    arg_hint: None,
                    aliases: Vec::new(),
                    hidden: false,
                },
                CommandInfo {
                    name: "review".into(),
                    short: None,
                    description: "A skill".into(),
                    kind: CommandKind::Skill,
                    owner: "user".into(),
                    args: Vec::new(),
                    arg_hint: Some("[pr]".into()),
                    aliases: Vec::new(),
                    hidden: false,
                },
            ],
        })
        .await
        .unwrap();
    busy(&mut runtime);

    for line in ["/compact", "/review 12", "/add-dir /tmp"] {
        runtime.run_or_defer(line.to_string()).await.unwrap();
    }

    assert_eq!(
        runtime.surface.deferred_commands,
        ["/compact", "/review 12", "/add-dir /tmp"]
    );
    assert!(nothing_sent(rx).await);
}
