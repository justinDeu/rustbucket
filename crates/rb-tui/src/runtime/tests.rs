use super::*;
use crate::lua::AutocompleteOptions;
use crate::render_tree::{LineNode, TextNode};
use crate::state::TuiSnapshot;
use crate::theme::{ThemeRegistry, UiColor, UiStyle, UiTheme};
use ratatui::backend::TestBackend;
use ratatui::style::{Color, Modifier};
use rb_client::link::{MemoryDaemon, MemoryLink, memory_link};
use rb_ipc::BatchApprovalItem;

#[tokio::test]
async fn attach_startup_without_cursor_requests_snapshot() {
    let (_dir, mut runtime, log) = make_runtime_logging().await;
    runtime.initialize_attach("s-1".into(), None).await.unwrap();
    assert!(matches!(
        &sent(&log).await[..],
        [ClientRequest::Subscribe { from_seq: None, .. }]
    ));
}

#[tokio::test]
async fn attach_startup_renders_replay_before_metadata_and_fails_closed() {
    for reject in [false, true] {
        let (_dir, mut runtime, log) = make_runtime_logging().await;
        runtime
            .initialize_attach("s-1".into(), Some(0x1234_0000_0000))
            .await
            .unwrap();
        assert!(matches!(
            &sent(&log).await[..],
            [ClientRequest::Subscribe {
                from_seq: Some(0x1234_0000_0000),
                ..
            }]
        ));
        let ask = || ServerEvent::BatchApprovalRequested {
            session_id: "s-1".into(),
            items: vec![BatchApprovalItem {
                tool_use_id: None,
                grants: None,
                cwd: None,
                approval_id: "ap-1".into(),
                tool_name: "shell".into(),
                args: serde_json::json!({"cmd": "echo review"}),
                reason: "review".into(),
                mode: "regular".into(),
                matched_rules: vec![],
                has_preview: false,
                preview: None,
                choices: vec![],
                editable: None,
                served: false,
                auto_review: None,
            }],
            held_allow: vec![],
        };
        runtime.handle_server_event(ask()).await.unwrap();
        let mut terminal = ratatui::Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal.draw(|frame| runtime.draw(frame).unwrap()).unwrap();
        let screen: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(screen.contains("echo review"), "{screen}");
        assert_eq!(sent(&log).await.len(), 1, "render must not answer");
        assert!(runtime.status.attaching.is_some());
        if reject {
            runtime
                .handle_server_event(ServerEvent::AttachRejected {
                    session_id: "s-1".into(),
                    reason: "denied".into(),
                })
                .await
                .unwrap();
        } else {
            assert!(runtime.begin_reconnect().is_err());
        }
        assert!(runtime.status.attaching.is_none());
        assert!(runtime.snapshot.session_id.is_none());
        assert!(runtime.snapshot.approval.batch.is_empty());
        assert!(!runtime.link_connected());
        runtime.handle_server_event(ask()).await.unwrap();
        assert!(runtime.snapshot.approval.batch.is_empty());
        assert_eq!(sent(&log).await.len(), 1);
    }
}

#[tokio::test]
async fn attach_startup_ack_preserves_replay_or_replaces_with_complete_snapshot() {
    for replayed in [true, false] {
        let (_dir, mut runtime, _log) = make_runtime_logging().await;
        runtime
            .initialize_attach("s-1".into(), Some(0x1234_0000_0000))
            .await
            .unwrap();
        runtime
            .snapshot
            .transcript
            .messages
            .push(rb_ipc::TranscriptMessage::system_text("replay"));
        runtime
            .handle_server_event(ServerEvent::Subscribed {
                earlier: 0,
                session_id: "s-1".into(),
                permission_mode: None,
                mode_stamp: None,
                is_input_owner: false,
                provider: Some("provider".into()),
                model: None,
                reasoning_effort: None,
                replayed,
                last_seq: 9,
                plugins: None,
                project: None,
                transcript: vec![rb_ipc::TranscriptMessage::system_text("complete prefix")],
            })
            .await
            .unwrap();
        assert!(runtime.status.attaching.is_none());
        assert_eq!(
            runtime.snapshot.provider.current.as_deref(),
            Some("provider")
        );
        assert_eq!(runtime.snapshot.transcript.messages.len(), 1);
        assert_eq!(
            last_transcript_text(&runtime),
            if replayed {
                "replay"
            } else {
                "complete prefix"
            }
        );
    }
}

// -----------------------------------------------------------------------
// Fake client
// -----------------------------------------------------------------------

// The runtime talks to the daemon through a `DaemonLink`. The tests give it
// an in-memory link (`rb_client::link::memory_link`) and play the daemon at
// its other end: they read what the runtime sends and answer, hang up, or
// hand a reconnect the daemon that comes next.

fn test_theme_registry() -> ThemeRegistry {
    let mut registry = ThemeRegistry::default();
    let mut styles = BTreeMap::new();
    styles.insert(
        "accent".to_string(),
        UiStyle {
            fg: Some(UiColor::Hex("#ff0000".to_string())),
            bg: Some(UiColor::Hex("#0000ff".to_string())),
            bold: true,
            ..Default::default()
        },
    );
    registry
        .register(UiTheme {
            id: "test".to_string(),
            palette: BTreeMap::new(),
            styles,
            links: Default::default(),
            source: "test".to_string(),
            ..Default::default()
        })
        .unwrap();
    registry
}

/// The texts of the messages the msg layer holds, newest first: what the
/// notices a test makes become when the shipped layer stands.
pub(super) fn msg_texts(runtime: &TuiRuntime) -> Vec<String> {
    runtime
        .lua
        .eval_json(
            r#"local out = {}
               for _, rec in ipairs(rb.ui.msg.history()) do out[#out + 1] = rec.text end
               return out"#,
        )
        .unwrap()
        .as_array()
        .map(|rows| {
            rows.iter()
                .map(|v| v.as_str().unwrap_or_default().to_string())
                .collect()
        })
        .unwrap_or_default()
}

// -----------------------------------------------------------------------
// key_event_to_chord tests
// -----------------------------------------------------------------------

fn make_key(code: crossterm::event::KeyCode, mods: KeyModifiers) -> KeyEvent {
    KeyEvent::new(code, mods)
}

#[test]
fn key_events_map_to_the_chord_that_names_them() {
    // (key code, modifiers, chord key, ctrl, alt)
    for (code, mods, key, ctrl, alt) in [
        (KeyCode::Enter, KeyModifiers::NONE, "enter", false, false),
        (KeyCode::Char('c'), KeyModifiers::CONTROL, "c", true, false),
        (KeyCode::Esc, KeyModifiers::NONE, "esc", false, false),
        (KeyCode::PageUp, KeyModifiers::NONE, "pageup", false, false),
    ] {
        let chord = key_event_to_chord(make_key(code, mods)).unwrap();
        assert_eq!(
            (chord.key.as_str(), chord.ctrl, chord.alt),
            (key, ctrl, alt),
            "{code:?}"
        );
    }
}

#[test]
fn hold_key_helpers_resolve_space_and_chars() {
    assert!(hold_key_matches(&KeyCode::Char(' '), "space"));
    assert!(hold_key_matches(&KeyCode::Char('x'), "x"));
    assert!(!hold_key_matches(&KeyCode::Char(' '), "x"));
    assert!(!hold_key_matches(&KeyCode::Enter, "space"));
    assert_eq!(hold_key_char("space"), Some(' '));
    assert_eq!(hold_key_char("a"), Some('a'));
    assert_eq!(hold_key_char("<C-S-d>"), None); // not a single text key
}

// -----------------------------------------------------------------------
// resolve_named_action tests
// -----------------------------------------------------------------------

#[test]
fn named_actions_resolve_to_their_ui_action_and_unknown_names_to_none() {
    assert!(matches!(resolve_named_action("quit"), Some(UiAction::Quit)));
    assert!(matches!(
        resolve_named_action("input.submit"),
        Some(UiAction::Input(InputAction::Submit))
    ));
    match resolve_named_action("transcript.scroll_up") {
        Some(UiAction::Scroll { panel, rows }) => {
            assert_eq!(panel, "transcript");
            assert!(rows > 0);
        }
        other => panic!("unexpected: {other:?}"),
    }
    assert!(matches!(
        resolve_named_action("approval.respond_yes"),
        Some(UiAction::ApprovalRespond { approved: true })
    ));
    assert!(resolve_named_action("does_not_exist").is_none());
}

// -----------------------------------------------------------------------
// line_start / line_end tests
// -----------------------------------------------------------------------

#[test]
fn line_start_finds_start_of_current_line() {
    assert_eq!(super::win_input::edit::line_start("abc\ndef\nghi", 0), 0);
    assert_eq!(super::win_input::edit::line_start("abc\ndef\nghi", 3), 0);
    assert_eq!(super::win_input::edit::line_start("abc\ndef\nghi", 4), 4);
    assert_eq!(super::win_input::edit::line_start("abc\ndef\nghi", 7), 4);
    assert_eq!(super::win_input::edit::line_start("abc\ndef\nghi", 8), 8);
}

#[test]
fn line_end_finds_end_of_current_line() {
    assert_eq!(super::win_input::edit::line_end("abc\ndef\nghi", 0), 3);
    assert_eq!(super::win_input::edit::line_end("abc\ndef\nghi", 4), 7);
    assert_eq!(super::win_input::edit::line_end("abc\ndef\nghi", 8), 11);
}

// -----------------------------------------------------------------------
// InsertNewline / MoveUp / MoveDown / MoveStart / MoveEnd via dispatch
// -----------------------------------------------------------------------

#[tokio::test]
async fn insert_newline_action_inserts_linefeed_at_cursor() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.surface.mode = "insert".into();
    runtime.surface.input.text = "hello".into();
    runtime.surface.input.cursor = 5;

    runtime
        .dispatch_action(UiAction::Input(InputAction::InsertNewline))
        .await
        .expect("insert newline");

    assert_eq!(runtime.surface.input.text, "hello\n");
    assert_eq!(runtime.surface.input.cursor, 6);
}

#[tokio::test]
async fn shift_enter_keystroke_inserts_newline_not_submit() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.surface.mode = "insert".into();
    runtime.surface.input.text = "hello".into();
    runtime.surface.input.cursor = 5;

    let control = runtime
        .handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT))
        .await
        .expect("handle shift-enter");

    assert!(matches!(control, LoopControl::Continue));
    // Buffer must remain populated (not submitted+cleared) and contain a
    // newline at the cursor.
    assert_eq!(runtime.surface.input.text, "hello\n");
    assert_eq!(runtime.surface.input.cursor, 6);
}

#[tokio::test]
async fn ctrl_j_keystroke_inserts_newline_not_submit() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.surface.mode = "insert".into();
    runtime.surface.input.text = "hello".into();
    runtime.surface.input.cursor = 5;

    let control = runtime
        .handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL))
        .await
        .expect("handle ctrl-j");

    assert!(matches!(control, LoopControl::Continue));
    assert_eq!(runtime.surface.input.text, "hello\n");
    assert_eq!(runtime.surface.input.cursor, 6);
}

#[tokio::test]
async fn submit_preserves_internal_newlines() {
    let (_dir, mut runtime, rx) = make_runtime().await;
    runtime.surface.mode = "insert".into();
    runtime.surface.input.text = "line one\nline two".into();
    runtime.surface.input.cursor = runtime.surface.input.text.len();

    runtime
        .dispatch_action(UiAction::Input(InputAction::Submit))
        .await
        .expect("submit");

    let request = tokio::time::timeout(Duration::from_millis(100), rx)
        .await
        .expect("submit should send IPC")
        .expect("request capture should complete");

    match request {
        ClientRequest::SubmitInput { content, .. } => {
            assert_eq!(content, "line one\nline two");
        }
        other => panic!("expected SubmitInput, got {other:?}"),
    }

    // Input buffer cleared after submit.
    assert_eq!(runtime.surface.input.text, "");
    assert_eq!(runtime.surface.input.cursor, 0);
}

// The 80-column estimate used before the first frame would put "abcdefghijk"
// on one row, where Up has nowhere to go. After a draw the cursor must move
// over the rows the panel drew: three cells wide in an eight-column terminal.
#[tokio::test]
async fn move_up_uses_input_panel_wrap_width_after_draw() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.surface.mode = "insert".into();
    runtime.surface.input.text = "abcdefghijk".into();
    runtime.surface.input.cursor = 8;

    let mut terminal = ratatui::Terminal::new(TestBackend::new(8, 20)).unwrap();
    terminal
        .draw(|f| runtime.draw(f).expect("draw ok"))
        .unwrap();
    let input_state = runtime
        .surface
        .panel_state
        .get("input")
        .expect("input panel state");
    assert_eq!(
        input_state.get("content_width").and_then(|v| v.as_u64()),
        Some(3),
        "input panel must publish its wrap width: {input_state}"
    );

    runtime
        .dispatch_action(UiAction::Input(InputAction::MoveUp))
        .await
        .expect("move up");

    assert_eq!(runtime.surface.input.cursor, 5);
}

#[tokio::test]
async fn move_down_uses_input_panel_wrap_width_after_draw() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.surface.mode = "insert".into();
    runtime.surface.input.text = "abcdefghijk".into();
    runtime.surface.input.cursor = 4;

    let mut terminal = ratatui::Terminal::new(TestBackend::new(8, 20)).unwrap();
    terminal
        .draw(|f| runtime.draw(f).expect("draw ok"))
        .unwrap();

    runtime
        .dispatch_action(UiAction::Input(InputAction::MoveDown))
        .await
        .expect("move down");

    assert_eq!(runtime.surface.input.cursor, 7);
}

#[tokio::test]
async fn move_up_after_draw_does_not_jump_from_jumping_g_to_mates_period() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.surface.mode = "insert".into();
    runtime.surface.input.text = "asdasdfasdfasdfas hoi we asd doing today. more typing and more testing of wrapping here. hopefully we get this working here soon. right on mates. my fingers are crossed that this works. nope still not working and jumping from the g in that jumping to the period after mates when i do an up arrow.".into();
    runtime.surface.input.cursor = runtime
        .surface
        .input
        .text
        .find("g to the period")
        .expect("g in 'jumping to'");

    let mates_period = runtime
        .surface
        .input
        .text
        .find("mates when")
        .expect("mates before cursor row")
        + "mates".len();

    let mut terminal = ratatui::Terminal::new(TestBackend::new(80, 24)).unwrap();
    terminal
        .draw(|f| runtime.draw(f).expect("draw ok"))
        .unwrap();

    runtime
        .dispatch_action(UiAction::Input(InputAction::MoveUp))
        .await
        .expect("move up");

    assert_ne!(
        runtime.surface.input.cursor, mates_period,
        "up from the g in 'jumping to' must not jump to the period after mates"
    );
    assert!(
        runtime.surface.input.cursor < mates_period,
        "up should move to the previous visual row, not forward to mates period"
    );
}

#[tokio::test]
async fn move_up_into_indented_line_preserves_screen_column() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.surface.mode = "insert".into();
    runtime.surface.input.text = "    indented\nabcdef".into();
    runtime.surface.input.cursor = runtime
        .surface
        .input
        .text
        .find("cdef")
        .expect("cursor line text");

    let mut terminal = ratatui::Terminal::new(TestBackend::new(40, 10)).unwrap();
    terminal
        .draw(|f| runtime.draw(f).expect("draw ok"))
        .unwrap();

    runtime
        .dispatch_action(UiAction::Input(InputAction::MoveUp))
        .await
        .expect("move up");

    // Same screen column on the previous line means landing inside the
    // indentation, not skipping whitespace and jumping into "indented".
    assert_eq!(runtime.surface.input.cursor, 2);
}

#[tokio::test]
async fn move_up_in_multiline_input_moves_cursor_to_previous_line() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.surface.mode = "insert".into();
    runtime.surface.input.text = "abc\ndef".into();
    runtime.surface.input.cursor = 6; // between 'e' and 'f' on second line

    runtime
        .dispatch_action(UiAction::Input(InputAction::MoveUp))
        .await
        .expect("move up");

    // Column 2 on first line → byte 2.
    assert_eq!(runtime.surface.input.cursor, 2);
}

#[tokio::test]
async fn move_end_in_multiline_input_moves_to_end_of_current_line() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.surface.mode = "insert".into();
    runtime.surface.input.text = "abc\ndef".into();
    runtime.surface.input.cursor = 4; // start of "def"

    runtime
        .dispatch_action(UiAction::Input(InputAction::MoveEnd))
        .await
        .expect("move end");

    // End of "def" is byte 7.
    assert_eq!(runtime.surface.input.cursor, 7);
}

// -----------------------------------------------------------------------
// chord_to_char tests
// -----------------------------------------------------------------------

#[test]
fn chord_to_char_types_a_plain_key_and_ignores_ctrl_and_named_keys() {
    let chord = |key: &str, ctrl: bool| KeyChord {
        key: key.to_string(),
        ctrl,
        alt: false,
        shift: false,
    };
    assert_eq!(chord_to_char(&chord("a", false)), Some('a'));
    assert_eq!(chord_to_char(&chord("a", true)), None);
    assert_eq!(chord_to_char(&chord("enter", false)), None);
}

#[test]
fn space_key_event_normalizes_to_space_token() {
    // The space bar must produce the same token `<Space>` parses to so
    // normal-mode `<Space>` bindings resolve.
    let chord = key_event_to_chord(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE))
        .expect("space chord");
    assert_eq!(chord.key, "space");
    // …yet still type a literal space in insert mode.
    assert_eq!(chord_to_char(&chord), Some(' '));
}

#[test]
fn transcript_nav_named_actions_resolve() {
    assert!(matches!(
        resolve_named_action("mode.normal_enter"),
        Some(UiAction::EnterNormalMode)
    ));
    assert!(matches!(
        resolve_named_action("mode.insert_return"),
        Some(UiAction::ReturnToInsert)
    ));
    assert!(matches!(
        resolve_named_action("transcript.cursor_next"),
        Some(UiAction::TranscriptCursor { delta: 1 })
    ));
    assert!(matches!(
        resolve_named_action("transcript.toggle_fold"),
        Some(UiAction::ToggleFold)
    ));
    assert!(matches!(
        resolve_named_action("transcript.open_all_folds"),
        Some(UiAction::SetAllFolds { open: true })
    ));
    assert!(matches!(
        resolve_named_action("transcript.thinking_toggle"),
        Some(UiAction::ToggleThinking)
    ));
}

// -----------------------------------------------------------------------
// default_draw_resolves_layout_from_lua
// -----------------------------------------------------------------------

#[test]
fn default_layout_registered_after_stdlib() {
    let host = UiLuaHost::new().unwrap();
    host.load_stdlib().unwrap();

    let layouts = host.registries.layouts.lock().unwrap();
    assert!(
        layouts.get("default").is_some(),
        "stdlib must register a 'default' layout"
    );
    let rects = layouts
        .solve("default", ratatui::layout::Rect::new(0, 0, 80, 24))
        .expect("solve should succeed");
    assert!(
        !rects.is_empty(),
        "default layout solve should produce at least one panel rect"
    );
}

#[tokio::test]
async fn a_layout_naming_a_missing_panel_is_left_out_with_an_error() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("init.lua"),
        "rb.ui.layout.register('bad', { root = { direction = 'vertical', \
         children = { { panel = 'missing_panel', grow = 1 } } } })",
    )
    .unwrap();
    let loaded = build_lua_host(dir.path(), &[]).expect("a build always succeeds");
    assert!(
        loaded
            .problems
            .iter()
            .any(|p| p.error && p.message.contains("missing_panel")),
        "{:?}",
        loaded.problems
    );
    assert!(
        loaded
            .host
            .registries
            .layouts
            .lock()
            .unwrap()
            .get("bad")
            .is_none()
    );
    loaded.host.validate_registries().expect("nothing dangles");
}

// A file that does not run fails the build, with the file in the error.
#[tokio::test]
async fn a_broken_init_file_is_a_diagnostic_and_the_ui_loads() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("init.lua"),
        "this is not valid lua ;;; syntax error",
    )
    .unwrap();
    let loaded = build_lua_host(dir.path(), &[]).expect("the UI loads");
    let problem = loaded.problems.iter().find(|p| p.error).expect("a problem");
    assert!(problem.message.contains("init.lua"), "{problem:?}");
    let mut diagnostics = UiDiagnostics::default();
    lifecycle::report_load_problems(&mut diagnostics, &loaded.problems);
    assert!(
        diagnostics
            .all()
            .iter()
            .any(|d| d.severity == UiDiagnosticSeverity::Error && d.message.contains("init.lua"))
    );
}

/// The build these tests' clients and fake daemons report.
pub(super) const TEST_BUILD: &str = "0.1.0+test";

pub(super) async fn test_client_with_capture() -> (
    tempfile::TempDir,
    MemoryLink,
    tokio::sync::oneshot::Receiver<ClientRequest>,
) {
    let (link, mut daemon) = memory_link(TEST_BUILD);
    let (tx, rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        // Capture the first request. The daemon hangs up after it.
        if let Some((_, request)) = daemon.next_request().await {
            let _ = tx.send(request);
        }
    });
    (tempfile::tempdir().unwrap(), link, rx)
}

/// A link whose daemon welcomed it and then hung up: every subsequent `send`
/// fails, and a reconnect reaches the daemons `MemoryDaemon::successor`
/// prepares. For exercising IPC-failure fallback paths.
pub(super) async fn test_client_disconnected() -> (MemoryLink, MemoryDaemon) {
    let (link, mut daemon) = memory_link(TEST_BUILD);
    daemon.hang_up();
    (link, daemon)
}

pub(super) async fn make_runtime() -> (
    tempfile::TempDir,
    TuiRuntime,
    tokio::sync::oneshot::Receiver<ClientRequest>,
) {
    let (dir, client, rx) = test_client_with_capture().await;
    (dir, make_runtime_with_client(client), rx)
}

/// A clipboard that holds what a test put in it, so a paste never reaches the
/// machine's own.
#[derive(Default)]
pub(super) struct FakeClipboard {
    pub image: std::sync::Mutex<Option<crate::clipboard::ClipboardImage>>,
}

impl crate::clipboard::ClipboardImages for FakeClipboard {
    fn read_image(&self) -> Result<Option<crate::clipboard::ClipboardImage>> {
        Ok(self.image.lock().unwrap().clone())
    }
    fn write_png(&self, png: &[u8]) -> Result<()> {
        *self.image.lock().unwrap() = Some(crate::clipboard::ClipboardImage {
            media_type: "image/png".into(),
            data: png.to_vec(),
        });
        Ok(())
    }
}

pub(super) fn make_runtime_with_client(client: impl DaemonLink + 'static) -> TuiRuntime {
    let lua = UiLuaHost::new().unwrap();
    lua.load_stdlib().unwrap();
    // A cold transcript builds in wall-clock slices, so how many frames it
    // takes depends on how busy the machine is. Tests that count frames set
    // their own clock; the rest build the history in one frame.
    lua.eval_json("rb.ui.history_slice_ms = math.huge; return true")
        .unwrap();
    let plugin_sources = crate::lua::test_support::sources(std::path::Path::new(""));
    TuiRuntime {
        diagrams: Default::default(),
        client: Box::new(client),
        dictation_rx: tokio::sync::mpsc::unbounded_channel().1,
        dictation_tx: tokio::sync::mpsc::unbounded_channel().0,
        dictation_capture: None,
        dictation_capture_deadline: None,
        dictation_pipeline: None,
        dictation_refine: None,
        dictation_hold_since: None,
        dictation_hold_last_press: None,
        dictation_hold_repeating: false,
        pending_editor: None,
        clipboard_images: std::sync::Arc::new(FakeClipboard::default()),
        leave: Default::default(),
        snapshot: CachedSnapshot::new(TuiSnapshot::from(crate::state::SessionView {
            session_id: Some("s-1".into()),
            ..Default::default()
        })),
        surface: SurfaceState {
            parent_draft: None,
            child_histories: Default::default(),
            input: InputState::default(),
            focus: None,
            mode: "normal".into(),
            mode_before_approval: None,
            approval_expanded: false,
            approval_details: false,
            approval_feedback: None,
            approval_text: Default::default(),
            approval_grant: Default::default(),
            approval_quiet: Default::default(),
            approval_reviewable: None,
            approval_fallback: false,
            approval_rect: ratatui::layout::Rect::default(),
            approval_card_shown: None,
            approval_card_key: 0,
            approval_card_declined: None,
            parent_approval_ids: Vec::new(),
            staged_approvals: Default::default(),
            scroll_offsets: BTreeMap::new(),
            panel_state: BTreeMap::new(),
            transcript_selection: None,
            transcript_mouse_area: None,
            transcript_jump_hint: None,
            modal_stack: Vec::new(),
            recap: Default::default(),
            waiting_since: None,
            transcript_scroll: None,
            transcript_scroll_at: None,
            abandoned_open: None,
            autocomplete_selected: 0,
            autocomplete_moved_for: None,
            autocomplete_dismissed: None,
            autocomplete_rev: 0,
            autocomplete_open: false,
            hidden_panels: BTreeSet::new(),
            code_block_selection: None,
            transcript_cursor: None,
            pending_cursor_visibility: None,
            folds: std::collections::HashMap::new(),
            thinking_flipped: false,
            deferred_commands: Vec::new(),
            pulling_back: Vec::new(),
            pending_submissions: Vec::new(),
            attachments: Vec::new(),
            search_nav: Default::default(),
            search_input: String::new(),
            search_query: None,
            search_matches: Vec::new(),
            current_match_idx: None,
            turns: Default::default(),
            question: Default::default(),
            inspection: None,
        },
        diagnostics: UiDiagnostics::default(),
        lua,

        config_dir: std::path::PathBuf::new(),
        ui_plugins: plugin_sources.bundled(),
        ui_build: Default::default(),
        plugin_sources,
        plugin_dirs: Vec::new(),
        unlock: false,
        launch_wait: Default::default(),
        render_cache: {
            // Action-only tests assume a reviewable terminal. Rendering tests
            // replace this geometry with the actual final layout on first draw.
            let mut cache = PanelRenderCache::new();
            cache.areas.insert("input".into(), Rect::new(0, 0, 80, 24));
            cache
        },
        search_cache: Default::default(),
        last_frame_timing: FrameDrawTiming::default(),
        playback: None,
        key_buf: KeyBuffer::new(),
        cancel_deadline: None,
        interrupt_transition: None,
        start_instant: Instant::now(),
        arg_fetch_requested: std::collections::HashSet::new(),
        skills_list_requested: false,
        mode_list_requested: None,
        next_mode_picker_id: 0,
        status: super::status::StatusState::new(TEST_BUILD.into()),
        lua_ui: super::lua_ui::LuaUi::new(),
        mention: super::mention_complete::MentionCompleter::new(),
    }
}

// The raw transcript must survive a failed RefineDictation IPC send: it is
// inserted at the cursor (like the no-refine path) and the failure is
// reported as a dictation error.
#[tokio::test]
async fn dictation_refine_send_failure_inserts_raw_transcript() {
    let (client, _daemon) = test_client_disconnected().await;
    let mut runtime = make_runtime_with_client(client);
    runtime.dictation_refine = Some(crate::dictation::DictationRefineParams {
        provider: "openai".into(),
        model: "gpt-4o-mini".into(),
        prompt: String::new(),
        temperature: None,
    });

    runtime
        .handle_dictation_event(crate::dictation::DictationEvent::TextReady(
            "hello world".into(),
        ))
        .await
        .unwrap();

    assert_eq!(
        runtime.surface.input.text, "hello world",
        "raw transcript must be preserved when the refine send fails"
    );
    let reg = runtime.lua.registries.dictation.lock().unwrap();
    assert_eq!(reg.phase(), crate::dictation::DictationPhase::Error);
}

#[tokio::test]
async fn batch_approval_request_enters_approval_mode() {
    let (_dir, mut runtime, _rx) = make_runtime().await;

    runtime
        .handle_server_event(ServerEvent::BatchApprovalRequested {
            session_id: "s-1".into(),
            items: vec![BatchApprovalItem {
                tool_use_id: None,
                grants: None,
                cwd: None,
                approval_id: "ap-1".into(),
                tool_name: "shell".into(),
                args: serde_json::json!({ "cmd": "rm -rf /tmp/x" }),
                reason: "needs approval".into(),
                mode: "regular".into(),
                matched_rules: vec!["rule.ask-shell".into()],
                has_preview: false,
                preview: None,
                choices: Vec::new(),
                editable: None,
                served: false,
                auto_review: None,
            }],
            held_allow: vec![],
        })
        .await
        .unwrap();

    assert_eq!(runtime.surface.mode, "approval");
    // Approval is no longer a modal — it renders in the input panel.
    assert!(runtime.surface.modal_stack.is_empty());
}

#[tokio::test]
async fn batch_approval_response_sends_decisions() {
    let (_dir, mut runtime, rx) = make_runtime().await;
    runtime.surface.mode = "normal".into();

    runtime
        .handle_server_event(ServerEvent::BatchApprovalRequested {
            session_id: "s-1".into(),
            items: vec![BatchApprovalItem {
                tool_use_id: None,
                grants: None,
                cwd: None,
                approval_id: "ap-1".into(),
                tool_name: "shell".into(),
                args: serde_json::json!({ "cmd": "rm -rf /tmp/x" }),
                reason: "needs approval".into(),
                mode: "regular".into(),
                matched_rules: vec!["rule.ask-shell".into()],
                has_preview: false,
                preview: None,
                choices: Vec::new(),
                editable: None,
                served: false,
                auto_review: None,
            }],
            held_allow: vec![],
        })
        .await
        .unwrap();

    paint_card(&mut runtime);
    let control = runtime
        .dispatch_action(UiAction::ApprovalRespond { approved: true })
        .await
        .unwrap();
    assert!(matches!(control, LoopControl::Continue));

    let request = tokio::time::timeout(Duration::from_millis(100), rx)
        .await
        .expect("expected batch approval response request")
        .expect("request capture should complete");
    match request {
        ClientRequest::BatchApprovalResponse {
            session_id,
            decisions,
        } => {
            assert_eq!(session_id, "s-1");
            assert_eq!(decisions.len(), 1);
            let dec = decisions.get("ap-1").expect("ap-1 decision");
            assert!(dec.approved);
            assert_eq!(dec.scope, rb_ipc::ApprovalScope::Once);
        }
        other => panic!("expected BatchApprovalResponse, got {other:?}"),
    }

    assert_eq!(runtime.surface.mode, "normal");
    assert!(runtime.snapshot.approval.batch.is_empty());
    assert!(
        !runtime
            .surface
            .modal_stack
            .iter()
            .any(|modal| modal == "approval"),
        "approval modal should be dismissed"
    );
}

#[tokio::test]
async fn approval_card_answers_only_what_is_painted_and_denies_unseen_calls() {
    let (_dir, mut runtime, log) = make_runtime_logging().await;
    runtime
        .handle_server_event(ServerEvent::BatchApprovalRequested {
            session_id: "s-1".into(),
            items: vec![shell_item("card-1"), shell_item("card-2")],
            held_allow: vec![],
        })
        .await
        .unwrap();
    runtime.surface.approval_quiet = Default::default();
    // Not painted yet: a positive answer must be refused.
    runtime
        .handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE))
        .await
        .unwrap();
    assert!(
        runtime.surface.staged_approvals.is_empty(),
        "not painted yet"
    );
    assert!(runtime.surface.approval_reviewable.is_none());
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 30)).unwrap();
    terminal.draw(|frame| runtime.draw(frame).unwrap()).unwrap();
    assert_eq!(
        runtime.surface.approval_reviewable.as_deref(),
        Some("card-1")
    );
    runtime
        .handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE))
        .await
        .unwrap();
    assert_eq!(
        runtime.surface.staged_approvals["card-1"].scope,
        rb_ipc::ApprovalScope::Project
    );
    // The next card is not painted yet, so its marker is cleared again.
    assert_eq!(runtime.surface.approval_reviewable, None);
    runtime.surface.approval_quiet = Default::default();
    runtime
        .handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE))
        .await
        .unwrap();
    assert_eq!(
        runtime.snapshot.approval.batch.len(),
        1,
        "new card not painted"
    );
    // A denial never needs a painted card.
    runtime
        .handle_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE))
        .await
        .unwrap();
    let requests = sent(&log).await;
    assert_eq!(requests.len(), 1);
    let ClientRequest::BatchApprovalResponse { decisions, .. } = &requests[0] else {
        panic!("expected decisions")
    };
    assert!(decisions["card-1"].approved);
    assert!(!decisions["card-2"].approved);
}

/// Independent calls must each be shown and answered, including session grants.
#[tokio::test]
async fn approvals_of_independent_calls_are_answered_one_at_a_time() {
    let (_dir, mut runtime, log) = make_runtime_logging().await;
    runtime.surface.mode = "normal".into();
    for id in ["ap-1", "ap-2"] {
        runtime
            .handle_server_event(ServerEvent::BatchApprovalRequested {
                session_id: "s-1".into(),
                items: vec![BatchApprovalItem {
                    served: true,
                    ..shell_item(id)
                }],
                held_allow: vec![],
            })
            .await
            .unwrap();
    }
    assert_eq!(runtime.snapshot.approval.batch.len(), 2);
    runtime.surface.approval_quiet = crate::state::KeyQuiet::default();
    paint_card(&mut runtime);
    runtime
        .dispatch_action(UiAction::ApprovalRespondSession)
        .await
        .unwrap();
    let requests = sent(&log).await;
    let ClientRequest::BatchApprovalResponse { decisions, .. } = &requests[0] else {
        panic!("expected approval response: {requests:?}");
    };
    assert_eq!(decisions.len(), 1);
    assert_eq!(decisions["ap-1"].scope, rb_ipc::ApprovalScope::Session);
    assert_eq!(runtime.snapshot.approval.batch.len(), 1);
    assert_eq!(runtime.snapshot.approval.batch[0].approval_id, "ap-2");
    assert_eq!(runtime.surface.mode, "approval");
    assert!(!runtime.surface.approval_quiet.admit(Instant::now()));
    runtime
        .dispatch_action(UiAction::ApprovalRespond { approved: false })
        .await
        .unwrap();
    let requests = sent(&log).await;
    let ClientRequest::BatchApprovalResponse { decisions, .. } = &requests[1] else {
        panic!("expected second approval response: {requests:?}");
    };
    assert_eq!(decisions.len(), 1);
    assert!(!decisions["ap-2"].approved);
    assert!(runtime.snapshot.approval.batch.is_empty());
    assert_eq!(runtime.surface.mode, "normal");
}

#[tokio::test]
async fn remote_approval_changes_discard_the_old_feedback_editor() {
    for change in ["resolved", "next", "replaced"] {
        let (_dir, mut runtime, log) = make_runtime_logging().await;
        runtime.surface.mode = "insert".into();
        runtime
            .handle_server_event(ServerEvent::BatchApprovalRequested {
                session_id: "s-1".into(),
                items: vec![shell_item("old")],
                held_allow: vec![],
            })
            .await
            .unwrap();
        if change == "next" {
            runtime
                .handle_server_event(ServerEvent::BatchApprovalRequested {
                    session_id: "s-1".into(),
                    items: vec![BatchApprovalItem {
                        served: true,
                        ..shell_item("next")
                    }],
                    held_allow: vec![],
                })
                .await
                .unwrap();
        }
        runtime
            .dispatch_action(UiAction::ApprovalComment)
            .await
            .unwrap();
        type_on_card(&mut runtime, "old feedback").await;
        assert!(runtime.surface.approval_feedback.is_some());
        runtime.surface.approval_quiet = crate::state::KeyQuiet::default();
        let event = if change == "replaced" {
            ServerEvent::BatchApprovalRequested {
                session_id: "s-1".into(),
                items: vec![shell_item("new")],
                held_allow: vec![],
            }
        } else {
            ServerEvent::BatchApprovalResolved {
                session_id: "s-1".into(),
                approval_ids: vec!["old".into()],
            }
        };
        runtime.handle_server_event(event).await.unwrap();
        assert_eq!(runtime.surface.approval_feedback, None, "{change}");
        assert_eq!(
            runtime.surface.approval_text,
            crate::state::ApprovalText::Comment,
            "{change}"
        );
        if change == "resolved" {
            assert_eq!(runtime.surface.mode, "insert");
            type_on_card(&mut runtime, "x").await;
            assert_eq!(runtime.surface.input.text, "x");
        } else {
            assert_eq!(runtime.surface.mode, "approval");
            assert!(!runtime.surface.approval_quiet.admit(Instant::now()));
        }
        assert!(
            sent(&log).await.is_empty(),
            "{change}: feedback must not answer another card"
        );
    }
}

pub(super) fn shell_item(id: &str) -> BatchApprovalItem {
    BatchApprovalItem {
        tool_use_id: None,
        grants: None,
        cwd: None,
        approval_id: id.into(),
        tool_name: "shell".into(),
        args: serde_json::json!({ "command": "cargo build" }),
        reason: "needs approval".into(),
        mode: "regular".into(),
        matched_rules: vec![],
        has_preview: false,
        preview: None,
        choices: Vec::new(),
        editable: None,
        served: false,
        auto_review: None,
    }
}

/// Draw one frame so the card is on screen: positive answers are only
/// taken against a painted card.
pub(super) fn paint_card(runtime: &mut TuiRuntime) {
    let mut terminal = ratatui::Terminal::new(TestBackend::new(80, 24)).unwrap();
    terminal.draw(|frame| runtime.draw(frame).unwrap()).unwrap();
}

async fn type_on_card(runtime: &mut TuiRuntime, text: &str) {
    for c in text.chars() {
        runtime
            .handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE))
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn approving_with_a_comment_sends_the_words_with_the_approval() {
    let (_dir, mut runtime, log) = make_runtime_logging().await;
    runtime.surface.mode = "insert".into();
    runtime
        .handle_server_event(ServerEvent::BatchApprovalRequested {
            session_id: "s-1".into(),
            items: vec![shell_item("ap-1"), shell_item("ap-2")],
            held_allow: vec![],
        })
        .await
        .unwrap();
    paint_card(&mut runtime);

    runtime
        .dispatch_action(UiAction::ApprovalComment)
        .await
        .unwrap();
    assert_eq!(runtime.surface.approval_feedback.as_deref(), Some(""));
    assert_eq!(
        runtime.surface.approval_text,
        crate::state::ApprovalText::Comment
    );
    assert_eq!(runtime.snapshot.approval.batch.len(), 2, "nothing sent yet");
    type_on_card(&mut runtime, "but quietly").await;
    runtime
        .handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
        .await
        .unwrap();

    assert!(sent(&log).await.is_empty(), "first card only stages");
    assert_eq!(runtime.snapshot.approval.batch[0].approval_id, "ap-2");
    runtime
        .dispatch_action(UiAction::ApprovalRespond { approved: false })
        .await
        .unwrap();
    let requests = sent(&log).await;
    let ClientRequest::BatchApprovalResponse { decisions, .. } = &requests[0] else {
        panic!("expected BatchApprovalResponse, got {requests:?}");
    };
    // The comment rides on the first call, so the model reads it once.
    let first = &decisions["ap-1"];
    assert!(first.approved);
    assert_eq!(first.scope, rb_ipc::ApprovalScope::Once);
    assert_eq!(first.reason.as_deref(), Some("but quietly"));
    assert!(!decisions["ap-2"].approved);
    assert_eq!(decisions["ap-2"].reason, None);
    assert!(runtime.snapshot.approval.batch.is_empty());
    assert_eq!(
        runtime.surface.approval_text,
        crate::state::ApprovalText::Comment
    );
    assert_eq!(runtime.surface.approval_feedback, None);
}

#[tokio::test]
async fn parent_decisions_survive_served_interleaving_and_batch_replay() {
    let (_dir, mut runtime, log) = make_runtime_logging().await;
    runtime
        .handle_server_event(ServerEvent::BatchApprovalRequested {
            session_id: "s-1".into(),
            items: vec![shell_item("a"), shell_item("b")],
            held_allow: vec![],
        })
        .await
        .unwrap();
    paint_card(&mut runtime);
    runtime
        .dispatch_action(UiAction::ApprovalRespondSession)
        .await
        .unwrap();
    assert!(sent(&log).await.is_empty());
    runtime
        .handle_server_event(ServerEvent::BatchApprovalRequested {
            session_id: "s-1".into(),
            items: vec![BatchApprovalItem {
                served: true,
                ..shell_item("served")
            }],
            held_allow: vec![],
        })
        .await
        .unwrap();
    runtime
        .handle_server_event(ServerEvent::BatchApprovalRequested {
            session_id: "s-1".into(),
            items: vec![shell_item("a"), shell_item("b")],
            held_allow: vec![],
        })
        .await
        .unwrap();
    assert_eq!(runtime.snapshot.approval.batch[0].approval_id, "b");
    runtime
        .dispatch_action(UiAction::ApprovalRespond { approved: false })
        .await
        .unwrap();
    let requests = sent(&log).await;
    let ClientRequest::BatchApprovalResponse { decisions, .. } = &requests[0] else {
        panic!("{requests:?}")
    };
    assert_eq!(decisions.len(), 2);
    assert_eq!(decisions["a"].scope, rb_ipc::ApprovalScope::Session);
    assert!(!decisions["b"].approved);
    assert_eq!(runtime.snapshot.approval.batch[0].approval_id, "served");
    paint_card(&mut runtime);
    runtime
        .dispatch_action(UiAction::ApprovalRespond { approved: true })
        .await
        .unwrap();
    let requests = sent(&log).await;
    let ClientRequest::BatchApprovalResponse { decisions, .. } = &requests[1] else {
        panic!("{requests:?}")
    };
    assert_eq!(decisions.len(), 1);
    assert!(decisions["served"].approved);
}

#[tokio::test]
async fn replaced_or_cancelled_parent_discards_staged_decisions() {
    for cancelled in [false, true] {
        let (_dir, mut runtime, log) = make_runtime_logging().await;
        runtime
            .handle_server_event(ServerEvent::BatchApprovalRequested {
                session_id: "s-1".into(),
                items: vec![shell_item("a"), shell_item("b")],
                held_allow: vec![],
            })
            .await
            .unwrap();
        paint_card(&mut runtime);
        runtime
            .dispatch_action(UiAction::ApprovalRespondSession)
            .await
            .unwrap();
        if cancelled {
            runtime
                .handle_server_event(ServerEvent::TurnCancelled {
                    session_id: "s-1".into(),
                })
                .await
                .unwrap();
            assert!(
                runtime
                    .snapshot
                    .approval
                    .batch
                    .iter()
                    .all(|item| item.served)
            );
            assert!(runtime.surface.staged_approvals.is_empty());
        }
        runtime
            .handle_server_event(ServerEvent::BatchApprovalRequested {
                session_id: "s-1".into(),
                items: vec![shell_item("c")],
                held_allow: vec![],
            })
            .await
            .unwrap();
        runtime
            .dispatch_action(UiAction::ApprovalRespond { approved: false })
            .await
            .unwrap();
        let requests = sent(&log).await;
        let ClientRequest::BatchApprovalResponse { decisions, .. } = &requests[0] else {
            panic!("{requests:?}")
        };
        assert_eq!(decisions.len(), 1);
        assert!(!decisions["c"].approved);
    }
}

#[tokio::test]
async fn session_change_discards_staged_parent_decisions() {
    let (_dir, mut runtime, log) = make_runtime_logging().await;
    runtime
        .handle_server_event(ServerEvent::BatchApprovalRequested {
            session_id: "s-1".into(),
            items: vec![shell_item("a"), shell_item("b")],
            held_allow: vec![],
        })
        .await
        .unwrap();
    paint_card(&mut runtime);
    runtime
        .dispatch_action(UiAction::ApprovalRespondSession)
        .await
        .unwrap();
    runtime
        .handle_server_event(ServerEvent::SessionOpened {
            earlier: 0,
            session_id: "s-2".into(),
            messages: vec![],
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
            config_paths: vec![],
            plugins: None,
            project: None,
        })
        .await
        .unwrap();
    assert!(runtime.surface.staged_approvals.is_empty());
    runtime
        .handle_server_event(ServerEvent::BatchApprovalRequested {
            session_id: "s-2".into(),
            items: vec![shell_item("c")],
            held_allow: vec![],
        })
        .await
        .unwrap();
    runtime
        .dispatch_action(UiAction::ApprovalRespond { approved: false })
        .await
        .unwrap();
    let requests = sent(&log).await;
    let ClientRequest::BatchApprovalResponse {
        session_id,
        decisions,
    } = &requests[0]
    else {
        panic!("{requests:?}")
    };
    assert_eq!(session_id, "s-2");
    assert_eq!(decisions.len(), 1);
    assert!(!decisions["c"].approved);
}

/// A served call has no turn to read a comment; parent comments belong only
/// to the selected parent card.
#[tokio::test]
async fn a_comment_goes_with_the_turns_call_and_not_with_a_served_one() {
    let (_dir, mut runtime, log) = make_runtime_logging().await;
    runtime.surface.mode = "insert".into();
    let served = BatchApprovalItem {
        served: true,
        ..shell_item("ap-served")
    };
    runtime
        .handle_server_event(ServerEvent::BatchApprovalRequested {
            session_id: "s-1".into(),
            items: vec![served.clone()],
            held_allow: vec![],
        })
        .await
        .unwrap();
    // Served calls alone: nothing reads a comment.
    runtime
        .dispatch_action(UiAction::ApprovalComment)
        .await
        .unwrap();
    assert_eq!(
        runtime.surface.approval_text,
        crate::state::ApprovalText::Comment
    );

    runtime
        .handle_server_event(ServerEvent::BatchApprovalRequested {
            session_id: "s-1".into(),
            items: vec![shell_item("ap-turn")],
            held_allow: vec![],
        })
        .await
        .unwrap();
    paint_card(&mut runtime);
    runtime
        .dispatch_action(UiAction::ApprovalComment)
        .await
        .unwrap();
    type_on_card(&mut runtime, "quietly").await;
    runtime
        .handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
        .await
        .unwrap();

    let requests = sent(&log).await;
    let ClientRequest::BatchApprovalResponse { decisions, .. } = &requests[0] else {
        panic!("expected BatchApprovalResponse, got {requests:?}");
    };
    assert_eq!(decisions["ap-turn"].reason.as_deref(), Some("quietly"));
    assert!(!decisions.contains_key("ap-served"));
    assert_eq!(runtime.snapshot.approval.batch[0].approval_id, "ap-served");
    assert_eq!(runtime.surface.mode, "approval");
}

#[tokio::test]
async fn a_comment_left_empty_is_a_plain_approval_and_escape_goes_back_to_the_card() {
    let (_dir, mut runtime, log) = make_runtime_logging().await;
    runtime.surface.mode = "insert".into();
    runtime
        .handle_server_event(ServerEvent::BatchApprovalRequested {
            session_id: "s-1".into(),
            items: vec![shell_item("ap-1")],
            held_allow: vec![],
        })
        .await
        .unwrap();
    paint_card(&mut runtime);

    runtime
        .dispatch_action(UiAction::ApprovalComment)
        .await
        .unwrap();
    type_on_card(&mut runtime, "never mind").await;
    runtime
        .handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
        .await
        .unwrap();
    assert_eq!(runtime.surface.approval_feedback, None);
    assert_eq!(
        runtime.surface.approval_text,
        crate::state::ApprovalText::Comment
    );
    assert_eq!(runtime.snapshot.approval.batch.len(), 1, "the card is back");
    assert!(sent(&log).await.is_empty());

    runtime
        .dispatch_action(UiAction::ApprovalComment)
        .await
        .unwrap();
    type_on_card(&mut runtime, "  ").await;
    runtime
        .handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
        .await
        .unwrap();
    let requests = sent(&log).await;
    let ClientRequest::BatchApprovalResponse { decisions, .. } = &requests[0] else {
        panic!("expected BatchApprovalResponse, got {requests:?}");
    };
    assert!(decisions["ap-1"].approved);
    assert_eq!(decisions["ap-1"].reason, None);
}

#[tokio::test]
async fn a_plan_card_takes_no_comment() {
    let (_dir, mut runtime, _rx) = runtime_with_plan_card().await;
    runtime
        .dispatch_action(UiAction::ApprovalComment)
        .await
        .unwrap();
    assert_eq!(runtime.surface.approval_feedback, None);
    assert_eq!(
        runtime.surface.approval_text,
        crate::state::ApprovalText::Comment
    );
}

#[tokio::test]
async fn user_submit_marks_streaming_waiting_for_spinner() {
    let (_dir, mut runtime, rx) = make_runtime().await;

    let control = runtime
        .handle_user_input("hello there".into())
        .await
        .expect("submit ok");
    assert!(matches!(control, LoopControl::Continue));

    assert!(
        runtime.surface.waiting_since.is_some(),
        "submit should arm the waiting timer"
    );
    assert!(
        runtime.snapshot.transcript.streaming.waiting,
        "submit should flip streaming.waiting so the spinner appears \
             before the daemon emits AssistantMessageStart"
    );
    assert_eq!(runtime.snapshot.daemon.status, "streaming");

    let request = tokio::time::timeout(Duration::from_millis(100), rx)
        .await
        .expect("send message request must arrive")
        .expect("request capture");
    match request {
        ClientRequest::SubmitInput {
            session_id,
            content,
            mentions,
            ..
        } => {
            assert_eq!(session_id, "s-1");
            assert_eq!(content, "hello there");
            assert!(mentions.is_empty());
        }
        other => panic!("expected SubmitInput, got {other:?}"),
    }
}

#[tokio::test]
async fn first_assistant_text_delta_clears_streaming_waiting() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.surface.waiting_since = Some(Instant::now());
    runtime.snapshot.transcript.streaming.waiting = true;

    runtime
        .handle_server_event(ServerEvent::AssistantTextDelta { text: "hi".into() })
        .await
        .unwrap();

    assert!(
        !runtime.snapshot.transcript.streaming.waiting,
        "first text delta should retire the thinking spinner"
    );
    assert!(runtime.surface.waiting_since.is_none());
}

#[tokio::test]
async fn spawn_dispatch_keeps_spinner_armed_until_ready() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime
        .handle_server_event(ServerEvent::AssistantMessageStart)
        .await
        .unwrap();
    runtime
        .handle_server_event(ServerEvent::AssistantToolUseStart {
            id: "spawn-call".into(),
            name: "spawn".into(),
        })
        .await
        .unwrap();
    assert!(runtime.surface.waiting_since.is_some());
    assert!(runtime.is_agent_running());
    runtime.surface.input.text = "steering draft".into();
    runtime
        .handle_server_event(ServerEvent::TurnReady {
            session_id: "s-1".into(),
        })
        .await
        .unwrap();
    assert!(runtime.surface.waiting_since.is_none());
    assert!(!runtime.is_agent_running());
    assert_eq!(runtime.surface.input.text, "steering draft");
}

#[tokio::test]
async fn assistant_message_with_tools_keeps_spinner_armed() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    // Simulate the start of a turn: the spinner timer is armed and the
    // first assistant message streams in.
    runtime.surface.waiting_since = Some(Instant::now());

    // The assistant message requested a tool. The pre-reduce intercept
    // clears `waiting_since` (it treats AssistantMessageFinished as a
    // content/turn boundary), but the post-reduce re-arm must put it back
    // because the turn continues into tool execution + post-tool inference.
    let msg = rb_ipc::TranscriptMessage {
        id: "asst-1".into(),
        role: rb_ipc::Role::Assistant,
        content: vec![rb_ipc::ContentBlock::ToolUse {
            id: "t1".into(),
            name: "read_file".into(),
            input: serde_json::json!({}),
            preview: None,
        }],
        created_at: 0,
    };
    runtime
        .handle_server_event(ServerEvent::AssistantMessageFinished { message: msg })
        .await
        .unwrap();

    assert!(
        runtime.snapshot.transcript.streaming.tools_executing,
        "tool_uses should mark tools_executing"
    );
    assert!(
        runtime.surface.waiting_since.is_some(),
        "the spinner timer must stay armed across the post-tool window so the \
             activity indicator does not go dark during post-tool inference"
    );
}

#[tokio::test]
async fn pending_approval_disarms_spinner() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.surface.mode = "normal".into();
    // A tool-using message left tools_executing set and the timer armed.
    runtime.snapshot.transcript.streaming.tools_executing = true;
    runtime.surface.waiting_since = Some(Instant::now());

    // The daemon now needs approval for the batch: the turn is blocked on
    // the user, not the model, so the spinner timer must disarm.
    runtime
        .handle_server_event(ServerEvent::BatchApprovalRequested {
            session_id: "s-1".into(),
            items: vec![BatchApprovalItem {
                tool_use_id: None,
                grants: None,
                cwd: None,
                approval_id: "ap-1".into(),
                tool_name: "shell".into(),
                args: serde_json::json!({ "cmd": "ls" }),
                reason: "needs approval".into(),
                mode: "regular".into(),
                matched_rules: vec![],
                has_preview: false,
                preview: None,
                choices: Vec::new(),
                editable: None,
                served: false,
                auto_review: None,
            }],
            held_allow: vec![],
        })
        .await
        .unwrap();

    assert!(
        runtime.surface.waiting_since.is_none(),
        "a pending approval must disarm the thinking spinner"
    );
}

#[tokio::test]
async fn batch_approval_request_stores_all_items() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.surface.mode = "normal".into();

    runtime
        .handle_server_event(ServerEvent::BatchApprovalRequested {
            session_id: "s-1".into(),
            items: vec![
                BatchApprovalItem {
                    tool_use_id: None,
                    grants: None,
                    cwd: None,
                    approval_id: "ap-1".into(),
                    tool_name: "shell".into(),
                    args: serde_json::json!({ "cmd": "ls" }),
                    reason: "needs approval".into(),
                    mode: "regular".into(),
                    matched_rules: vec!["rule.ask-shell".into()],
                    has_preview: false,
                    preview: None,
                    choices: Vec::new(),
                    editable: None,
                    served: false,
                    auto_review: None,
                },
                BatchApprovalItem {
                    tool_use_id: None,
                    grants: None,
                    cwd: None,
                    approval_id: "ap-2".into(),
                    tool_name: "file_write".into(),
                    args: serde_json::json!({ "path": "/tmp/x" }),
                    reason: "needs approval".into(),
                    mode: "regular".into(),
                    matched_rules: vec!["rule.ask-file-write".into()],
                    has_preview: false,
                    preview: None,
                    choices: Vec::new(),
                    editable: None,
                    served: false,
                    auto_review: None,
                },
            ],
            held_allow: vec![],
        })
        .await
        .unwrap();

    assert_eq!(runtime.snapshot.approval.batch.len(), 2);
    assert_eq!(runtime.snapshot.approval.batch[0].approval_id, "ap-1");
    assert_eq!(runtime.snapshot.approval.batch[1].approval_id, "ap-2");
    assert_eq!(runtime.surface.mode, "approval");
}

#[tokio::test]
async fn cancel_during_waiting_since_sends_cancel_turn() {
    let (_dir, mut runtime, rx) = make_runtime().await;
    runtime.surface.waiting_since = Some(Instant::now());

    let control = runtime.handle_cancel_or_exit().await.unwrap();
    assert!(matches!(control, LoopControl::Continue));
    assert!(
        runtime.snapshot.daemon.status.contains("cancelling"),
        "expected cancelling status, got: {}",
        runtime.snapshot.daemon.status
    );

    let request = rx.await.expect("cancel request");
    match request {
        ClientRequest::CancelTurn { session_id } => assert_eq!(session_id, "s-1"),
        other => panic!("expected CancelTurn, got {other:?}"),
    }
}

#[tokio::test]
async fn esc_while_streaming_sends_cancel_turn() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    let (_dir, mut runtime, rx) = make_runtime().await;
    // Simulate the agent being mid-turn so `is_agent_running()`
    // returns true.
    runtime.surface.waiting_since = Some(Instant::now());

    let control = runtime
        .handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::empty()))
        .await
        .unwrap();
    assert!(matches!(control, LoopControl::Continue));

    let request = rx.await.expect("cancel request");
    match request {
        ClientRequest::InterruptForQueue { session_id, .. } => assert_eq!(session_id, "s-1"),
        other => panic!("expected InterruptForQueue, got {other:?}"),
    }
}

#[tokio::test]
async fn esc_when_idle_does_not_cancel() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    let (_dir, mut runtime, mut rx) = make_runtime().await;
    // No waiting_since, no streaming state.
    let control = runtime
        .handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::empty()))
        .await
        .unwrap();
    assert!(matches!(control, LoopControl::Continue));
    // Esc falls through to keymap resolution; no CancelTurn IPC
    // request should land on the wire.
    assert!(
        rx.try_recv().is_err(),
        "idle Esc must not generate a CancelTurn request"
    );
}

#[tokio::test]
async fn turn_cancelled_clears_waiting_since() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.surface.waiting_since = Some(Instant::now());

    runtime
        .handle_server_event(ServerEvent::TurnCancelled {
            session_id: "s-1".into(),
        })
        .await
        .unwrap();

    assert!(
        runtime.surface.waiting_since.is_none(),
        "turn cancellation should clear the pending-first-token spinner"
    );
}

#[tokio::test]
async fn error_event_clears_waiting_since() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.surface.waiting_since = Some(Instant::now());

    runtime
        .handle_server_event(ServerEvent::Error {
            message: "boom".into(),
            code: None,
        })
        .await
        .unwrap();

    assert!(
        runtime.surface.waiting_since.is_none(),
        "error events should clear the pending-first-token spinner"
    );
}

#[tokio::test]
async fn lua_registered_providers_command_sends_list_providers() {
    let (_dir, mut runtime, log) = make_runtime_logging().await;
    runtime.snapshot.session_id = Some("s-1".into());
    runtime
        .execute_command("/providers", "s-1".to_string())
        .await
        .expect("execute /providers");
    // `/providers` opens the picker the UI's Lua draws, which fetches the
    // list so the rows (and their auth status) populate — keeping the
    // ListProviders IPC and its autocomplete-cache side effect intact.
    runtime.pump_ui_effects().await.expect("pump");
    let requests = sent(&log).await;
    assert!(
        requests
            .iter()
            .any(|r| matches!(r, ClientRequest::ListProviders)),
        "expected ListProviders, got {requests:?}"
    );
}

#[tokio::test]
async fn lua_registered_usage_command_opens_a_window_and_requests_usage() {
    let (_dir, mut runtime, rx) = make_runtime().await;
    runtime.snapshot.session_id = Some("s-1".into());
    runtime
        .execute_command("/usage", "s-1".into())
        .await
        .unwrap();
    let request = tokio::time::timeout(Duration::from_millis(100), rx)
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(request, ClientRequest::ListProviderUsage { session_id, .. } if session_id == "s-1")
    );
    // The view is a kit window; its rows are covered by the UI specs.
    let effects = runtime.lua.registries.effects.drain();
    assert!(
        effects
            .iter()
            .any(|effect| matches!(effect, crate::lua::UiEffect::WinOpen(_))),
        "usage window"
    );
}

#[tokio::test]
async fn agents_types_command_sends_list_agents() {
    let (_dir, mut runtime, rx) = make_runtime().await;

    let control = runtime
        .execute_command("/agents types", "s-1".to_string())
        .await
        .expect("execute /agents types");
    assert!(matches!(control, LoopControl::Continue));

    let request = tokio::time::timeout(Duration::from_millis(100), rx)
        .await
        .expect("expected /agents to send an IPC request")
        .expect("request capture should complete");
    match request {
        ClientRequest::ListAgents { session_id } => {
            assert_eq!(session_id, "s-1");
        }
        other => panic!("expected ListAgents, got {other:?}"),
    }
}

#[tokio::test]
async fn the_prompt_command_asks_for_the_report_of_the_session_or_an_agent() {
    for (line, agent) in [("/prompt", None), ("/prompt explore", Some("explore"))] {
        let (_dir, mut runtime, rx) = make_runtime().await;
        let control = runtime
            .execute_command(line, "s-1".to_string())
            .await
            .expect("execute /prompt");
        assert!(matches!(control, LoopControl::Continue));
        let request = tokio::time::timeout(Duration::from_millis(100), rx)
            .await
            .expect("expected /prompt to send an IPC request")
            .expect("request capture should complete");
        match request {
            ClientRequest::GetPrompt {
                session_id,
                agent: asked,
            } => {
                assert_eq!(session_id, "s-1");
                assert_eq!(asked.as_deref(), agent);
            }
            other => panic!("expected GetPrompt, got {other:?}"),
        }
    }
}

#[tokio::test]
async fn theme_command_answers_in_the_transcript() {
    // `/theme` with no argument opens a picker of the themes, the active
    // one chosen. It leaves nothing in the transcript until a theme is kept.
    let (_dir, mut runtime, _rx) = make_runtime().await;
    let before = runtime.snapshot.transcript.messages.len();

    let control = runtime
        .execute_command("/theme", "s-1".to_string())
        .await
        .expect("execute /theme");

    assert!(matches!(control, LoopControl::Continue));
    runtime.pump_ui_effects().await.unwrap();
    assert_eq!(runtime.snapshot.transcript.messages.len(), before);
    let Some(picker) = runtime.lua_ui.overlays.last() else {
        panic!("a theme picker opens");
    };
    assert_eq!(picker.spec.title, "Theme");
    let labels: Vec<&str> = picker.items.iter().map(|i| i.label.as_str()).collect();
    for id in COLOR_THEMES {
        assert!(
            labels.contains(&id),
            "/theme does not list {id}: {labels:?}"
        );
    }
    let shown = picker
        .selected_index()
        .map(|i| picker.items[i].label.as_str());
    assert_eq!(shown, Some("rustbucket"), "the active theme is chosen");
    assert_eq!(
        picker.items[picker.selected_index().unwrap()]
            .detail
            .as_deref(),
        Some("in use")
    );
}

/// The themes beside rustbucket, one-light, monokai and operator-mono-dark.
const COLOR_THEMES: [&str; 6] = [
    "catppuccin-mocha",
    "tokyo-night",
    "gruvbox-dark",
    "rose-pine",
    "nord",
    "solarized-light",
];

#[tokio::test]
async fn theme_command_switches_to_every_color_theme() {
    let (_dir, mut runtime, _rx) = make_runtime().await;

    for id in COLOR_THEMES {
        runtime
            .execute_command(&format!("/theme {id}"), "s-1".to_string())
            .await
            .unwrap_or_else(|e| panic!("execute /theme {id}: {e}"));
        let themes = runtime.lua.registries.themes.lock().unwrap();
        assert_eq!(themes.active_id(), Some(id));
    }
}

#[tokio::test]
async fn theme_command_switches_active_theme() {
    let (_dir, mut runtime, _rx) = make_runtime().await;

    runtime
        .execute_command("/theme one-light", "s-1".to_string())
        .await
        .expect("execute /theme one-light");

    let themes = runtime.lua.registries.themes.lock().unwrap();
    assert_eq!(
        themes.active_id(),
        Some("one-light"),
        "active theme must switch to one-light"
    );
}

/// The cells of `terminal` that hold `symbol`, with their foreground.
fn fg_of(terminal: &ratatui::Terminal<TestBackend>, symbol: &str) -> Vec<ratatui::style::Color> {
    terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .filter(|c| c.symbol() == symbol)
        .map(|c| c.fg)
        .collect()
}

#[tokio::test]
async fn the_overlays_take_their_colors_from_the_theme() {
    use ratatui::style::Color;
    let mut terminal = ratatui::Terminal::new(TestBackend::new(100, 30)).unwrap();
    for name in ["help"] {
        let (_dir, mut rt, _rx) = make_runtime().await;
        // A border color no stdlib theme uses.
        let border = crate::theme::UiStyle {
            fg: Some(crate::theme::UiColor::Hex("#010203".into())),
            ..Default::default()
        };
        let mut themes = rt.lua.registries.themes.lock().unwrap();
        let active = themes.active_id().expect("a theme is active").to_string();
        let mut theme = themes.get(&active).expect("the theme").clone();
        theme.styles.insert("ui.picker.border".to_string(), border);
        themes.replace(theme);
        drop(themes);
        rt.surface.modal_stack.push(name.to_string());
        terminal
            .draw(|frame| rt.draw(frame).expect("draw ok"))
            .unwrap();
        let corners = fg_of(&terminal, "\u{256d}");
        assert!(
            corners.contains(&Color::Rgb(1, 2, 3)),
            "{name}: the box does not use the theme's border: {corners:?}"
        );
        // Nothing is left to the terminal's own palette.
        let named = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .filter(|c| !matches!(c.fg, Color::Rgb(..) | Color::Reset))
            .count();
        assert_eq!(named, 0, "{name}: cells use a terminal palette color");
    }
}

/// A terminal too small for an overlay must not take the TUI down.
#[tokio::test]
async fn every_overlay_draws_on_a_tiny_terminal() {
    for (width, height) in [(1u16, 1u16), (10, 4), (24, 8), (40, 10)] {
        let (_dir, mut rt, _rx) = make_runtime().await;
        rt.surface.modal_stack.push("empty".to_string());
        let mut terminal = ratatui::Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| rt.draw(frame).expect("draw ok"))
            .unwrap_or_else(|e| panic!("{width}x{height}: {e}"));
    }
}

#[tokio::test]
async fn help_is_a_picker_that_keeps_the_keys_off_the_input() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.surface.mode = "insert".into();
    runtime
        .execute_command("/help", "s-1".to_string())
        .await
        .unwrap();
    runtime.pump_ui_effects().await.unwrap();
    assert_eq!(
        runtime.lua_ui.windows.wins.len(),
        1,
        "the help window is open"
    );
    let mut terminal = ratatui::Terminal::new(TestBackend::new(100, 30)).unwrap();
    let mut rows = |runtime: &mut TuiRuntime| {
        terminal
            .draw(|frame| runtime.draw(frame).expect("draw ok"))
            .unwrap();
        screen_rows(&terminal)
    };
    let first = rows(&mut runtime);
    assert!(first.iter().any(|r| r.contains("Help")), "{first:?}");
    assert!(first.iter().any(|r| r.contains("/add-dir")), "{first:?}");

    // Typing filters the list. It does not reach the input behind it.
    for c in "rewind".chars() {
        runtime
            .handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE))
            .await
            .unwrap();
    }
    assert_eq!(runtime.surface.input.text, "");
    runtime.expire_picker_pauses();
    let filtered = rows(&mut runtime);
    assert!(
        filtered.iter().any(|r| r.contains("/rewind")),
        "{filtered:?}"
    );
    assert!(
        !filtered.iter().any(|r| r.contains("/add-dir")),
        "the list is filtered: {filtered:?}"
    );

    runtime
        .handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
        .await
        .unwrap();
    runtime.pump_ui_effects().await.unwrap();
    assert_eq!(
        runtime.lua_ui.windows.wins.len(),
        0,
        "the help window closed"
    );
}

#[tokio::test]
async fn chrome_input_options_preserve_cursor_navigation_and_approval_cells() {
    for (width, height) in [(100, 30), (60, 20), (8, 6), (1, 1), (0, 0)] {
        for border in ["rounded", "none", "custom"] {
            let (_dir, mut runtime, _rx) = make_runtime().await;
            runtime.surface.mode = "insert".into();
            runtime.surface.input.text = "界e\u{301} abcdefghijklmnopqrstuvwxyz ".repeat(10);
            runtime.surface.input.cursor = runtime.surface.input.text.len();
            runtime.lua.registries.options.lock().unwrap().input =
                crate::input_layout::InputOptions {
                    border: border.into(),
                    prompt: "界".into(),
                    footer_hints: false,
                    footer_style: "ui.input.prompt".into(),
                    frame: crate::input_layout::InputFrame {
                        left: "▌".into(),
                        bottom: "▀".into(),
                        ..Default::default()
                    },
                    padding: crate::input_layout::InputPadding {
                        left: u16::from(border == "custom"),
                        ..Default::default()
                    },
                    ..Default::default()
                };
            let mut terminal = ratatui::Terminal::new(TestBackend::new(width, height)).unwrap();
            terminal.draw(|f| runtime.draw(f).unwrap()).unwrap();
            let screen = screen_rows(&terminal).join("\n");
            assert!(!screen.contains("enter sends"));
            if width >= 8 {
                let state = &runtime.surface.panel_state["input"];
                let x = state["cursor_x"].as_u64().unwrap() as u16;
                let y = state["cursor_y"].as_u64().unwrap() as u16;
                assert!(x < width && y < height);
                let cursor_style = runtime
                    .lua
                    .registries
                    .themes
                    .lock()
                    .unwrap()
                    .to_ratatui_style("ui.input.cursor");
                assert_eq!(
                    terminal.backend().buffer()[(x, y)].bg,
                    cursor_style.bg.unwrap()
                );
                let wrap_width = state["content_width"].as_u64().unwrap() as usize;
                let expected = {
                    let mut cache = runtime.lua.registries.input_wrap.lock().unwrap();
                    crate::input_layout::move_vertical(
                        &runtime.surface.input.text,
                        cache.rows(&runtime.surface.input.text, wrap_width),
                        runtime.surface.input.cursor,
                        -1,
                    )
                }
                .unwrap();
                runtime
                    .dispatch_action(UiAction::Input(InputAction::MoveUp))
                    .await
                    .unwrap();
                assert_eq!(runtime.surface.input.cursor, expected);
            }
            runtime.surface.mode = "approval".into();
            runtime.snapshot.approval.batch.push(crate::state::ApprovalRequestView {
                approval_id: "chrome".into(), tool_name: "shell".into(),
                args: serde_json::json!({"cmd":"echo review", "workdir":"/review", "run_in_background":true}),
                ..Default::default()
            });
            terminal.draw(|f| runtime.draw(f).unwrap()).unwrap();
            let configured = terminal.backend().buffer().clone();
            runtime.lua.registries.options.lock().unwrap().input = Default::default();
            terminal.draw(|f| runtime.draw(f).unwrap()).unwrap();
            // The review is the same card whatever the input options were.
            // The transcript above it may show a different part of its
            // welcome, since the draft sized the input box before the review.
            let now = terminal.backend().buffer();
            let card_top = (0..height)
                .find(|&y| {
                    (0..width)
                        .map(|x| configured[(x, y)].symbol())
                        .collect::<String>()
                        .contains("run shell")
                })
                .unwrap_or(0);
            for y in card_top..height {
                for x in 0..width {
                    assert_eq!(
                        configured[(x, y)],
                        now[(x, y)],
                        "approval must ignore normal-input options: {width}x{height}, {border}, cell {x},{y}"
                    );
                }
            }
        }
    }
}

#[tokio::test]
async fn chrome_autocomplete_options_draw_and_keep_selection_visible() {
    for (width, height) in [(100, 30), (60, 20), (8, 6), (1, 1)] {
        for placement in ["above", "below"] {
            for border in ["rounded", "none"] {
                let (_dir, mut runtime, _rx) = make_runtime().await;
                runtime.surface.mode = "insert".into();
                runtime.surface.input.text = "/".into();
                runtime.surface.input.cursor = 1;
                runtime.lua.registries.options.lock().unwrap().autocomplete = AutocompleteOptions {
                    border: border.into(),
                    placement: placement.into(),
                    max_rows: 2,
                    max_width: 40,
                    name_width: Some(16),
                    selection_marker: "▶ ".into(),
                    ..AutocompleteOptions::default()
                };
                for _ in 0..4 {
                    runtime
                        .handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE))
                        .await
                        .unwrap();
                }
                assert_eq!(runtime.surface.autocomplete_selected, 4);
                let chosen = runtime.compute_autocomplete_matches()[4].clone();
                let mut terminal = ratatui::Terminal::new(TestBackend::new(width, height)).unwrap();
                terminal.draw(|f| runtime.draw(f).unwrap()).unwrap();
                if width >= 60 {
                    let rows = screen_rows(&terminal);
                    assert_eq!(
                        rows.iter().filter(|r| r.contains('▶')).count(),
                        1,
                        "{}",
                        rows.join("\n")
                    );
                    assert!(
                        rows.iter().any(|r| r.contains('▶') && r.contains(&chosen)),
                        "{}",
                        rows.join("\n")
                    );
                }
                runtime
                    .handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE))
                    .await
                    .unwrap();
                assert!(
                    runtime
                        .surface
                        .input
                        .text
                        .starts_with(&format!("/{chosen}"))
                );
            }
        }
    }
}

#[tokio::test]
async fn chrome_autocomplete_preserves_final_input_cells_and_cursor() {
    for (width, height) in [(100, 30), (8, 6), (1, 1)] {
        for custom in [false, true] {
            for border in ["rounded", "none"] {
                let (_dir, mut runtime, _rx) = make_runtime().await;
                if custom {
                    let cfg_dir = tempfile::tempdir().unwrap();
                    let cfg = cfg_dir.path().join("test.lua");
                    std::fs::write(
                        &cfg,
                        r#"
                        rb.ui.layout.register("top-input", {
                          root = { direction = "vertical", children = {
                            { panel = "input", size = 3 },
                            { panel = "transcript", grow = 1 },
                          } },
                        })
                    "#,
                    )
                    .unwrap();
                    runtime.lua.run_test_file(&cfg).unwrap();
                    runtime
                        .lua
                        .registries
                        .layouts
                        .lock()
                        .unwrap()
                        .activate("top-input")
                        .unwrap();
                }
                runtime.surface.mode = "insert".into();
                runtime.surface.input.text = "/".into();
                runtime.surface.input.cursor = 1;
                {
                    let mut options = runtime.lua.registries.options.lock().unwrap();
                    options.autocomplete.placement = "below".into();
                    options.autocomplete.border = border.into();
                    options.autocomplete.max_rows = 100;
                    options.autocomplete.selection_marker = "▶".into();
                }
                // Navigate beyond the clipped window; rendering must not alter
                // the native candidate index or Tab acceptance, even if hidden.
                for _ in 0..10 {
                    runtime
                        .handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE))
                        .await
                        .unwrap();
                }
                let selected = runtime.surface.autocomplete_selected;
                let chosen = runtime.compute_autocomplete_matches()[selected].clone();
                let mut terminal = ratatui::Terminal::new(TestBackend::new(width, height)).unwrap();
                runtime.surface.autocomplete_dismissed = Some("/".into());
                let (_, baseline) = super::inspection::observe(|| {
                    terminal.draw(|f| runtime.draw(f).unwrap()).unwrap()
                });
                let cells = terminal.backend().buffer().clone();
                runtime.surface.autocomplete_dismissed = None;
                let (_, observed) = super::inspection::observe(|| {
                    terminal.draw(|f| runtime.draw(f).unwrap()).unwrap()
                });
                assert_eq!(
                    observed.cursor.as_ref().map(|c| (c.x, c.y)),
                    baseline.cursor.as_ref().map(|c| (c.x, c.y))
                );
                let input = observed.regions.iter().find(|r| r.id == "input");
                let baseline_input = baseline.regions.iter().find(|r| r.id == "input");
                assert_eq!(
                    input.map(|r| (r.x, r.y, r.width, r.height)),
                    baseline_input.map(|r| (r.x, r.y, r.width, r.height))
                );
                if let Some(input) = input {
                    for y in input.y..input.y + input.height {
                        for x in input.x..input.x + input.width {
                            assert_eq!(
                                cells[(x, y)],
                                terminal.backend().buffer()[(x, y)],
                                "{width}x{height}, custom={custom}, {border}, ({x},{y})"
                            );
                        }
                    }
                } else {
                    assert!(width < 60, "normal-sized input must remain visible");
                    assert!(observed.cursor.is_none(), "hidden input has no cursor");
                    assert!(!observed.regions.iter().any(|r| r.id == "autocomplete"));
                    assert_eq!(&cells, terminal.backend().buffer());
                }
                if let Some(cursor) = observed.cursor {
                    assert_eq!(
                        cells[(cursor.x, cursor.y)],
                        terminal.backend().buffer()[(cursor.x, cursor.y)]
                    );
                }
                let popup = observed.regions.iter().find(|r| r.id == "autocomplete");
                if let Some(popup) = popup {
                    let input = input.expect("a popup requires a rendered input panel");
                    assert!(popup.y + popup.height <= input.y || popup.y >= input.y + input.height);
                    if width >= 60 {
                        assert!(
                            screen_rows(&terminal)
                                .iter()
                                .any(|r| r.contains('▶') && r.contains(&chosen))
                        );
                        assert_eq!(popup.y >= input.y + input.height, custom);
                    }
                } else {
                    assert!(width < 60);
                    assert_eq!(&cells, terminal.backend().buffer());
                }
                assert_eq!(runtime.surface.autocomplete_selected, selected);
                runtime.surface.mode = "approval".into();
                runtime
                    .snapshot
                    .approval
                    .batch
                    .push(crate::state::ApprovalRequestView {
                        approval_id: "popup-safety".into(),
                        tool_name: "shell".into(),
                        args: serde_json::json!({"cmd": "echo review"}),
                        ..Default::default()
                    });
                runtime.surface.autocomplete_dismissed = Some("/".into());
                terminal.draw(|f| runtime.draw(f).unwrap()).unwrap();
                let approval_cells = terminal.backend().buffer().clone();
                runtime.surface.autocomplete_dismissed = None;
                let (_, approval) = super::inspection::observe(|| {
                    terminal.draw(|f| runtime.draw(f).unwrap()).unwrap()
                });
                assert!(!approval.regions.iter().any(|r| r.id == "autocomplete"));
                assert_eq!(&approval_cells, terminal.backend().buffer());
                runtime.snapshot.approval.batch.clear();
                runtime.surface.mode = "insert".into();
                runtime
                    .handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE))
                    .await
                    .unwrap();
                assert!(
                    runtime
                        .surface
                        .input
                        .text
                        .starts_with(&format!("/{chosen}"))
                );
            }
        }
    }
}

#[tokio::test]
async fn the_autocomplete_popup_stops_above_the_input_and_leaves_the_status_line_whole() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.surface.mode = "insert".into();
    runtime.surface.input.text = "/mo".into();
    runtime.surface.input.cursor = 3;
    let mut terminal = ratatui::Terminal::new(TestBackend::new(100, 30)).unwrap();
    terminal
        .draw(|frame| runtime.draw(frame).expect("draw ok"))
        .unwrap();
    let rows = screen_rows(&terminal);
    let prompt = rows
        .iter()
        .position(|r| r.contains("/mo") && r.contains('\u{276f}'))
        .expect("the input is on screen");
    assert!(
        rows[prompt - 1].contains('\u{256d}'),
        "the input box starts on the row above its text:\n{}",
        rows.join("\n")
    );
    assert!(
        rows[prompt - 2].contains('\u{2570}'),
        "the popup's bottom border sits on the row above the input box:\n{}",
        rows.join("\n")
    );
    let status = rows.last().expect("rows");
    assert!(
        status.contains("shortcuts") && status.contains('\u{2502}'),
        "the status line, under the box, is whole: {status}"
    );
}

#[tokio::test]
async fn theme_command_confirms_a_switch_and_names_the_themes_for_a_typo() {
    use rb_ipc::Role;
    let (_dir, mut runtime, _rx) = make_runtime().await;
    let last_system = |runtime: &TuiRuntime| {
        let message = runtime.snapshot.transcript.messages.last().unwrap();
        assert_eq!(message.role, Role::System);
        format!("{:?}", message.content)
    };

    runtime
        .execute_command("/theme one-light", "s-1".to_string())
        .await
        .unwrap();
    // A switch is a toast, not a transcript entry.
    runtime.pump_ui_effects().await.unwrap();
    let msgs = msg_texts(&runtime);
    assert_eq!(
        msgs,
        vec!["Theme set to one-light".to_string()],
        "one short sentence, with no code in it"
    );

    runtime
        .execute_command("/theme nonesuch", "s-1".to_string())
        .await
        .unwrap();
    let text = last_system(&runtime);
    assert!(text.contains("No theme named nonesuch"), "{text}");
    assert!(text.contains("monokai"), "the choices are named: {text}");
    let themes = runtime.lua.registries.themes.lock().unwrap();
    assert_eq!(
        themes.active_id(),
        Some("one-light"),
        "a typo changes nothing"
    );
}

#[tokio::test]
async fn mode_with_no_argument_opens_picker_and_selection_sends_mode() {
    use rb_ipc::{PermissionModeInfo, ServerEvent};
    let (_dir, mut runtime, log) = make_runtime_logging().await;
    let before = runtime.snapshot.transcript.messages.len();

    runtime
        .execute_command("/mode", "s-1".to_string())
        .await
        .unwrap();
    assert!(matches!(
        sent(&log).await.as_slice(),
        [ClientRequest::ListPermissionModes { .. }]
    ));

    runtime
        .handle_server_event(ServerEvent::PermissionModeList {
            modes: vec![
                PermissionModeInfo {
                    name: "plan".into(),
                    label: "Planning".into(),
                    description: Some("reads only".into()),
                },
                PermissionModeInfo {
                    name: "regular".into(),
                    label: "Regular".into(),
                    description: Some("asks first".into()),
                },
            ],
            current: "regular".into(),
            picker_id: Some(1),
        })
        .await
        .unwrap();
    assert_eq!(runtime.snapshot.transcript.messages.len(), before);
    let picker = runtime.lua_ui.overlays.last().expect("mode picker opens");
    assert_eq!(picker.spec.title, "Permission mode");
    assert_eq!(picker.items[0].label, "Planning");
    assert!(
        picker.items[1]
            .detail
            .as_deref()
            .unwrap()
            .contains("Current mode")
    );
    // The picker opens on the mode in use.
    assert_eq!(picker.selected_index(), Some(1));
    runtime
        .handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
        .await
        .unwrap();
    assert!(
        matches!(sent(&log).await.as_slice(), [ClientRequest::ListPermissionModes { .. }, ClientRequest::SetPermissionMode { session_id, mode }] if session_id == "s-1" && mode == "regular")
    );
    assert!(runtime.lua_ui.overlays.is_empty());
    assert_eq!(runtime.snapshot.transcript.messages.len(), before);

    // The reply that autocomplete asked for stays quiet.
    runtime
        .handle_server_event(ServerEvent::PermissionModeList {
            modes: vec![],
            current: "regular".into(),
            picker_id: None,
        })
        .await
        .unwrap();
    assert!(runtime.lua_ui.overlays.is_empty());
    assert_eq!(runtime.snapshot.transcript.messages.len(), before);
}

#[tokio::test]
async fn reconnect_invalidates_mode_picker_and_its_pending_reply() {
    use rb_ipc::ServerEvent;
    let (_dir, mut runtime, _log) = make_runtime_logging().await;
    runtime
        .execute_command("/mode", "s-1".into())
        .await
        .unwrap();
    runtime.begin_reconnect().unwrap();
    runtime
        .handle_server_event(ServerEvent::PermissionModeList {
            modes: vec![],
            current: "stale".into(),
            picker_id: Some(1),
        })
        .await
        .unwrap();
    assert!(runtime.lua_ui.overlays.is_empty());
    assert_ne!(
        runtime.snapshot.permission.current_mode.as_deref(),
        Some("stale")
    );
}

#[tokio::test]
async fn delayed_mode_reply_cannot_open_a_picker_in_another_session() {
    use rb_ipc::ServerEvent;
    let (link, mut daemon) = memory_link(TEST_BUILD);
    let mut runtime = make_runtime_with_client(link);
    simulate_turn_in_progress(&mut runtime);
    runtime
        .execute_command("/mode", "s-1".into())
        .await
        .unwrap();
    let (
        old_request_id,
        ClientRequest::ListPermissionModes {
            picker_id: Some(old),
            ..
        },
    ) = daemon.next_request().await.unwrap()
    else {
        panic!("mode request expected")
    };
    let responder = tokio::spawn(async move {
        while let Some((id, req)) = daemon.next_request().await {
            if matches!(req, ClientRequest::OpenSession { .. }) {
                // The old reply can arrive during the synchronous switch wait.
                daemon.reply(
                    old_request_id,
                    vec![ServerEvent::PermissionModeList {
                        modes: vec![],
                        current: "old".into(),
                        picker_id: Some(old),
                    }],
                );
                daemon.reply(
                    id,
                    vec![ServerEvent::SessionOpened {
                        earlier: 0,
                        session_id: "s-2".into(),
                        messages: vec![],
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
                        config_paths: vec![],
                        plugins: None,
                        project: None,
                    }],
                );
                break;
            }
        }
        daemon
    });
    assert!(runtime.switch_session("s-2".into(), false).await.unwrap());
    let mut daemon = responder.await.unwrap();
    runtime
        .handle_server_event(ServerEvent::PermissionModeList {
            modes: vec![],
            current: "old".into(),
            picker_id: Some(old),
        })
        .await
        .unwrap();
    assert!(runtime.lua_ui.overlays.is_empty());
    assert_ne!(
        runtime.snapshot.permission.current_mode.as_deref(),
        Some("old")
    );

    simulate_turn_in_progress(&mut runtime);
    runtime
        .execute_command("/mode", "s-2".into())
        .await
        .unwrap();
    let new = loop {
        let (_, request) = daemon.next_request().await.unwrap();
        if let ClientRequest::ListPermissionModes {
            picker_id: Some(id),
            ..
        } = request
        {
            break id;
        }
    };
    assert_ne!(old, new);
    runtime
        .handle_server_event(ServerEvent::PermissionModeList {
            modes: vec![],
            current: "old".into(),
            picker_id: Some(old),
        })
        .await
        .unwrap();
    assert!(runtime.lua_ui.overlays.is_empty());
    runtime
        .handle_server_event(ServerEvent::PermissionModeList {
            modes: vec![rb_ipc::PermissionModeInfo {
                name: "plan".into(),
                label: "Planning".into(),
                description: None,
            }],
            current: "regular".into(),
            picker_id: Some(new),
        })
        .await
        .unwrap();
    assert!(runtime.lua_ui.overlays.last().is_some());
    runtime
        .handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
        .await
        .unwrap();
    assert!(matches!(daemon.next_request().await.unwrap().1,
        ClientRequest::SetPermissionMode { session_id, mode } if session_id == "s-2" && mode == "plan"));
}

#[tokio::test]
async fn help_command_opens_modal_without_transcript_body() {
    use rb_ipc::{ContentBlock, Role};

    let (_dir, mut runtime, _rx) = make_runtime().await;

    let control = runtime
        .execute_command("/help", "s-1".to_string())
        .await
        .expect("execute /help");

    assert!(matches!(control, LoopControl::Continue));
    runtime.pump_ui_effects().await.unwrap();
    assert_eq!(
        runtime.lua_ui.windows.wins.len(),
        1,
        "/help opens a floating picker rather than a transcript line"
    );

    // The command echo (a User message) is expected, but the help body must
    // no longer be dumped into the transcript as a System message.
    let has_help_body = runtime.snapshot.transcript.messages.iter().any(|m| {
        m.role == Role::System
            && m.content
                .iter()
                .any(|b| matches!(b, ContentBlock::Text { text } if text.contains("commands:")))
    });
    assert!(
        !has_help_body,
        "/help must render in the float, not append the listing to the transcript"
    );
}

#[test]
fn render_node_applies_theme_styles_to_line_spans() {
    let theme = test_theme_registry();
    let mut terminal = ratatui::Terminal::new(TestBackend::new(8, 1)).unwrap();
    let node = RenderNode::Line(LineNode {
        id: None,
        fill: None,
        spans: vec![TextNode {
            fg: None,
            bg: None,
            id: None,
            text: "X".to_string(),
            style: Some("accent".to_string()),
            min_width: None,
            caret: false,
        }],
        style: None,
        align: Default::default(),
    });

    terminal
        .draw(|frame| {
            let area = frame.area();
            render_node_into_styled(node.clone(), frame, area, &theme);
        })
        .unwrap();

    let cell = &terminal.backend().buffer().content()[0];
    assert_eq!(cell.fg, Color::Rgb(255, 0, 0));
    assert_eq!(cell.bg, Color::Rgb(0, 0, 255));
    assert!(cell.modifier.contains(Modifier::BOLD));
}

#[test]
fn vstack_text_nodes_keep_multiline_content_visible() {
    let theme = test_theme_registry();
    let mut terminal = ratatui::Terminal::new(TestBackend::new(8, 3)).unwrap();
    let node = RenderNode::VStack(crate::render_tree::StackNode {
        id: None,
        children: vec![RenderNode::Text(TextNode {
            fg: None,
            bg: None,
            id: None,
            text: "first\nsecond".to_string(),
            style: Some("accent".to_string()),
            min_width: None,
            caret: false,
        })],
        gap: 0,
        constraints: Vec::new(),
    });

    terminal
        .draw(|frame| {
            let area = frame.area();
            render_node_into_styled(node.clone(), frame, area, &theme);
        })
        .unwrap();

    let buffer = terminal.backend().buffer();
    let second_row: String = (0..8).map(|x| buffer[(x, 1)].symbol()).collect();
    assert!(
        second_row.contains("second"),
        "expected multiline text on second row, got {second_row:?}"
    );
}

#[test]
fn transcript_stack_keeps_wrapped_assistant_text_visible() {
    let theme = test_theme_registry();
    let mut terminal = ratatui::Terminal::new(TestBackend::new(12, 5)).unwrap();
    let node = RenderNode::VStack(crate::render_tree::StackNode {
        id: None,
        children: vec![
            RenderNode::Line(LineNode {
                id: None,
                fill: None,
                spans: vec![TextNode {
                    fg: None,
                    bg: None,
                    id: None,
                    text: "◀ assistant".to_string(),
                    style: None,
                    min_width: None,
                    caret: false,
                }],
                style: None,
                align: Default::default(),
            }),
            RenderNode::Text(TextNode {
                fg: None,
                bg: None,
                id: None,
                text: "This assistant reply should wrap onto another line.".to_string(),
                style: Some("accent".to_string()),
                min_width: None,
                caret: false,
            }),
            RenderNode::Spacer(crate::render_tree::SpacerNode {
                id: None,
                height: 1,
            }),
        ],
        gap: 0,
        constraints: Vec::new(),
    });

    terminal
        .draw(|frame| {
            let area = frame.area();
            render_node_into_styled(node.clone(), frame, area, &theme);
        })
        .unwrap();

    let buffer = terminal.backend().buffer();
    let second_row: String = (0..12).map(|x| buffer[(x, 2)].symbol()).collect();
    assert!(
        !second_row.trim().is_empty(),
        "expected wrapped assistant text below first content row, got {second_row:?}"
    );
}

// -----------------------------------------------------------------------
// HStack / VStack per-child constraints (issue #60)
// -----------------------------------------------------------------------

fn marker_text(ch: &str) -> RenderNode {
    RenderNode::Text(TextNode {
        fg: None,
        bg: None,
        id: None,
        text: ch.to_string(),
        style: None,
        min_width: None,
        caret: false,
    })
}

fn top_row(buffer: &ratatui::buffer::Buffer, width: u16) -> String {
    (0..width).map(|x| buffer[(x, 0)].symbol()).collect()
}

#[test]
fn hstack_fixed_child_gets_exact_width_grow_children_share_remainder() {
    use crate::render_tree::{StackConstraint, StackNode};
    let theme = test_theme_registry();
    let mut terminal = ratatui::Terminal::new(TestBackend::new(30, 1)).unwrap();
    let node = RenderNode::HStack(StackNode {
        id: None,
        children: vec![marker_text("A"), marker_text("B"), marker_text("C")],
        gap: 0,
        constraints: vec![
            StackConstraint::Fixed(12),
            StackConstraint::Grow(1),
            StackConstraint::Grow(1),
        ],
    });

    terminal
        .draw(|frame| render_node_into_styled(node.clone(), frame, frame.area(), &theme))
        .unwrap();

    let buffer = terminal.backend().buffer();
    // Fixed child owns cols 0..12; the remaining 18 cols split evenly
    // between the two Grow(1) children (9 each): child B at x=12, C at x=21.
    assert_eq!(
        buffer[(0, 0)].symbol(),
        "A",
        "row: {:?}",
        top_row(buffer, 30)
    );
    assert_eq!(
        buffer[(12, 0)].symbol(),
        "B",
        "row: {:?}",
        top_row(buffer, 30)
    );
    assert_eq!(
        buffer[(21, 0)].symbol(),
        "C",
        "row: {:?}",
        top_row(buffer, 30)
    );
}

#[test]
fn hstack_grow_weights_split_remainder_proportionally() {
    use crate::render_tree::{StackConstraint, StackNode};
    let theme = test_theme_registry();
    let mut terminal = ratatui::Terminal::new(TestBackend::new(40, 1)).unwrap();
    let node = RenderNode::HStack(StackNode {
        id: None,
        children: vec![marker_text("A"), marker_text("B"), marker_text("C")],
        gap: 0,
        constraints: vec![
            StackConstraint::Fixed(10),
            StackConstraint::Grow(2),
            StackConstraint::Grow(1),
        ],
    });

    terminal
        .draw(|frame| render_node_into_styled(node.clone(), frame, frame.area(), &theme))
        .unwrap();

    let buffer = terminal.backend().buffer();
    // Fixed 10, remaining 30 split 2:1 => 20 and 10. B at x=10, C at x=30.
    assert_eq!(
        buffer[(0, 0)].symbol(),
        "A",
        "row: {:?}",
        top_row(buffer, 40)
    );
    assert_eq!(
        buffer[(10, 0)].symbol(),
        "B",
        "row: {:?}",
        top_row(buffer, 40)
    );
    assert_eq!(
        buffer[(30, 0)].symbol(),
        "C",
        "row: {:?}",
        top_row(buffer, 40)
    );
}

#[test]
fn hstack_empty_constraints_keeps_legacy_even_split() {
    use crate::render_tree::StackNode;
    let theme = test_theme_registry();
    let mut terminal = ratatui::Terminal::new(TestBackend::new(30, 1)).unwrap();
    let node = RenderNode::HStack(StackNode {
        id: None,
        children: vec![marker_text("A"), marker_text("B"), marker_text("C")],
        gap: 0,
        constraints: Vec::new(),
    });

    terminal
        .draw(|frame| render_node_into_styled(node.clone(), frame, frame.area(), &theme))
        .unwrap();

    let buffer = terminal.backend().buffer();
    // Legacy even split: 30 / 3 = 10 cells each.
    assert_eq!(
        buffer[(0, 0)].symbol(),
        "A",
        "row: {:?}",
        top_row(buffer, 30)
    );
    assert_eq!(
        buffer[(10, 0)].symbol(),
        "B",
        "row: {:?}",
        top_row(buffer, 30)
    );
    assert_eq!(
        buffer[(20, 0)].symbol(),
        "C",
        "row: {:?}",
        top_row(buffer, 30)
    );
}

#[test]
fn vstack_constraints_size_children_by_height() {
    use crate::render_tree::{StackConstraint, StackNode};
    let theme = test_theme_registry();
    let mut terminal = ratatui::Terminal::new(TestBackend::new(4, 5)).unwrap();
    let node = RenderNode::VStack(StackNode {
        id: None,
        children: vec![marker_text("top"), marker_text("bot")],
        gap: 0,
        constraints: vec![StackConstraint::Fixed(2), StackConstraint::Grow(1)],
    });

    terminal
        .draw(|frame| render_node_into_styled(node.clone(), frame, frame.area(), &theme))
        .unwrap();

    let buffer = terminal.backend().buffer();
    // Fixed 2 rows for "top"; "bot" starts at row 2.
    assert_eq!(buffer[(0, 0)].symbol(), "t");
    assert_eq!(buffer[(0, 2)].symbol(), "b");
}

#[tokio::test]
async fn transcript_bottom_shows_reported_final_line() {
    use rb_ipc::TranscriptMessage;
    let (_dir, mut runtime, _rx) = make_runtime().await;
    let text = "Smoke test passed; installed version is `7a1422b6`. All 7 focused configuration and reviewer-routing tests passed.\n\nDo the shell cards show `openai-chatgpt/gpt-5.6-sol` now? I can’t directly inspect the rendered UI yet.";
    // A stock oversized-paste notice is a single, over-wide Line. It must not
    // consume phantom wrapped rows before the report in the visible window.
    let config = _dir.path().join("test.lua");
    for (input_height, status_height) in [(3, 1), (7, 1), (11, 2)] {
        std::fs::write(
            &config,
            format!(
                r#"
            rb.ui.layout.replace("default", {{ root = {{
                direction = "vertical", children = {{
                    {{ direction = "horizontal", grow = 1, children = {{
                        {{ panel = "transcript", grow = 1 }},
                        {{ panel = "agents", width = 38 }},
                    }} }},
                    {{ panel = "statusline", height = {status_height} }},
                    {{ panel = "input", height = {input_height} }},
                }}
            }} }})
        "#
            ),
        )
        .unwrap();
        runtime.lua.run_test_file(&config).unwrap();
        for sidebar in [false, true, false] {
            if sidebar {
                runtime.surface.hidden_panels.remove("agents");
            } else {
                runtime.surface.hidden_panels.insert("agents".into());
            }
            for width in [10, 40, 120] {
                let width = width + if sidebar { 38 } else { 0 };
                for height in [16, 40] {
                    let mut terminal =
                        ratatui::Terminal::new(TestBackend::new(width, height)).unwrap();
                    runtime.snapshot.transcript.messages =
                        vec![TranscriptMessage::user_text("x\n".repeat(1_001))];
                    runtime.snapshot.transcript.streaming.text = "Smoke test passed;".into();
                    terminal.draw(|frame| runtime.draw(frame).unwrap()).unwrap();
                    runtime.snapshot.transcript.streaming.text = text.into();
                    for committed in [false, true, true] {
                        if committed && !runtime.snapshot.transcript.streaming.text.is_empty() {
                            runtime.snapshot.transcript.streaming.text.clear();
                            runtime
                                .snapshot
                                .transcript
                                .messages
                                .push(TranscriptMessage::assistant_text(text));
                        }
                        terminal.draw(|frame| runtime.draw(frame).unwrap()).unwrap();
                        let layouts = runtime.lua.registries.layouts.lock().unwrap();
                        let rects = layouts
                            .solve_with_hidden(
                                "default",
                                Rect::new(0, 0, width, height),
                                &runtime.surface.hidden_panels,
                            )
                            .unwrap();
                        let transcript = rects["transcript"];
                        let buffer = terminal.backend().buffer();
                        let rows: Vec<String> = (transcript.y..transcript.bottom())
                            .map(|y| {
                                (transcript.x..transcript.right())
                                    .map(|x| buffer[(x, y)].symbol())
                                    .collect()
                            })
                            .collect();
                        assert!(
                            rows.iter().any(|row| row.contains("yet.")),
                            "{width}x{height}, sidebar={sidebar}, input={input_height}, status={status_height}, committed={committed}: {rows:#?}"
                        );
                        assert_eq!(runtime.surface.scroll_offsets["transcript"], 0);
                    }
                }
            }
        }
    }
}

#[tokio::test]
async fn draw_updates_transcript_scroll_metadata_from_panel_state() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.snapshot.transcript.messages = vec![
        rb_ipc::TranscriptMessage::assistant_text(
            "one one one one one one one one one one one one",
        ),
        rb_ipc::TranscriptMessage::assistant_text(
            "two two two two two two two two two two two two",
        ),
    ];
    runtime
        .surface
        .scroll_offsets
        .insert("transcript".into(), 2);

    let mut terminal = ratatui::Terminal::new(TestBackend::new(40, 8)).unwrap();
    terminal
        .draw(|frame| runtime.draw(frame).expect("draw ok"))
        .expect("terminal draw ok");

    assert!(runtime.snapshot.scroll_pct.is_some());
    assert!(runtime.surface.panel_state.contains_key("transcript"));
}

// The Lua state table is built from the previous one and shares what did not
// change, with the messages taken on trust while they are equal. Whatever the
// snapshot went through, the table must hold what a plain conversion holds.
#[tokio::test]
async fn the_reused_state_table_always_matches_a_plain_conversion() {
    use rb_ipc::TranscriptMessage;
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.snapshot.transcript.messages = (0..30)
        .map(|i| TranscriptMessage::assistant_text(format!("message {i}")))
        .collect();
    let mut terminal = ratatui::Terminal::new(TestBackend::new(60, 12)).unwrap();
    // An empty Lua table reads back as an object, an empty list as `{}`.
    fn normalize(value: &mut serde_json::Value) {
        match value {
            serde_json::Value::Object(map) if map.is_empty() => {
                *value = serde_json::Value::Array(Vec::new())
            }
            serde_json::Value::Object(map) => map.values_mut().for_each(normalize),
            serde_json::Value::Array(items) => items.iter_mut().for_each(normalize),
            _ => {}
        }
    }
    let mut check = |runtime: &mut TuiRuntime, what: &str| {
        terminal
            .draw(|frame| runtime.draw(frame).expect("draw ok"))
            .unwrap();
        let state = runtime
            .lua
            .snapshot_to_value(&runtime.snapshot, "⠋")
            .unwrap();
        let mut got = crate::lua::lua_value_to_json_serde(state).unwrap();
        let mut want = runtime.snapshot.to_json().unwrap()["transcript"].take();
        // The panel writes the scroll position into the table, and the
        // snapshot keeps it separately.
        got["transcript"]["scroll_pct"] = serde_json::Value::Null;
        want["scroll_pct"] = serde_json::Value::Null;
        normalize(&mut got);
        normalize(&mut want);
        assert!(got["transcript"] == want, "{what}: the state table differs");
    };
    check(&mut runtime, "first frame");
    for chunk in ["a ", "streamed ", "reply"] {
        runtime.snapshot.transcript.streaming.text.push_str(chunk);
        check(&mut runtime, "streaming chunk");
    }
    runtime.snapshot.transcript.messages[4] = TranscriptMessage::assistant_text("edited in place");
    check(&mut runtime, "edited message");
    runtime.snapshot.daemon.status = "streaming".into();
    runtime.snapshot.transcript.streaming.text.push('!');
    check(&mut runtime, "status and chunk");
    runtime.snapshot.transcript.streaming.text.clear();
    runtime
        .snapshot
        .transcript
        .messages
        .push(TranscriptMessage::assistant_text("committed"));
    check(&mut runtime, "commit");
    runtime.snapshot.transcript.streaming.text.push_str("next");
    check(&mut runtime, "chunk after commit");
}

#[tokio::test]
async fn a_transcript_panel_that_fails_does_not_leave_a_stale_scroll_percentage() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.snapshot.transcript.messages = (0..60)
        .map(|i| rb_ipc::TranscriptMessage::assistant_text(format!("line {i}")))
        .collect();
    let mut terminal = ratatui::Terminal::new(TestBackend::new(40, 8)).unwrap();
    for _ in 0..2 {
        terminal
            .draw(|frame| runtime.draw(frame).expect("draw ok"))
            .unwrap();
    }
    let scroll_pct = |runtime: &TuiRuntime| -> mlua::Value {
        let state = runtime
            .lua
            .snapshot_to_value(&runtime.snapshot, "⠋")
            .unwrap();
        let mlua::Value::Table(state) = state else {
            panic!("state is not a table");
        };
        let mlua::Value::Table(transcript) = state.get::<mlua::Value>("transcript").unwrap() else {
            panic!("no transcript state");
        };
        transcript.get::<mlua::Value>("scroll_pct").unwrap()
    };
    assert!(matches!(scroll_pct(&runtime), mlua::Value::Number(_)));

    let cfg_dir = tempfile::tempdir().unwrap();
    let cfg = cfg_dir.path().join("test.lua");
    std::fs::write(
        &cfg,
        r#"rb.ui.panel.replace("transcript", { render = function() error("boom") end })"#,
    )
    .unwrap();
    runtime.lua.run_test_file(&cfg).unwrap();
    for _ in 0..2 {
        terminal
            .draw(|frame| runtime.draw(frame).expect("draw ok"))
            .unwrap();
    }
    assert!(runtime.snapshot.scroll_pct.is_none());
    assert!(
        matches!(scroll_pct(&runtime), mlua::Value::Nil),
        "the statusline would keep showing the last scroll position"
    );
}

// The draw path serializes the snapshot at most once per frame and reuses the
// cached serialization on identical frames. Once the runtime reaches a steady
// state (panels have written back their per-frame metadata), redrawing an
// unchanged snapshot must not re-serialize it.
#[tokio::test]
async fn draw_reuses_cached_snapshot_on_identical_frames() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.snapshot.transcript.messages = (0..200)
        .map(|i| rb_ipc::TranscriptMessage::assistant_text(format!("line {i}")))
        .collect();

    let mut terminal = ratatui::Terminal::new(TestBackend::new(60, 20)).unwrap();

    // Warm-up frames: the first draw serializes once, and panels may write back
    // metadata (scroll_pct) that dirties the snapshot for the following frame.
    terminal
        .draw(|frame| runtime.draw(frame).expect("draw ok"))
        .expect("terminal draw ok");
    terminal
        .draw(|frame| runtime.draw(frame).expect("draw ok"))
        .expect("terminal draw ok");

    let count_before = runtime.snapshot.serialize_count();

    // Steady state: two more identical frames must be pure cache hits.
    terminal
        .draw(|frame| runtime.draw(frame).expect("draw ok"))
        .expect("terminal draw ok");
    terminal
        .draw(|frame| runtime.draw(frame).expect("draw ok"))
        .expect("terminal draw ok");

    assert_eq!(
        runtime.snapshot.serialize_count(),
        count_before,
        "identical frames must reuse the cached snapshot serialization"
    );

    // A snapshot mutation invalidates the cache: the next frame re-serializes.
    runtime.snapshot.daemon.status = "streaming".into();
    terminal
        .draw(|frame| runtime.draw(frame).expect("draw ok"))
        .expect("terminal draw ok");
    assert!(
        runtime.snapshot.serialize_count() > count_before,
        "a snapshot change must force a re-serialization"
    );
}

// transcript_nav_position reports the item count and, when a transcript cursor
// is set, its 1-based position — reading the published item_map in place rather
// than cloning it (the #71 draw-path change). This locks the count/index
// semantics against that borrow rewrite.
#[tokio::test]
async fn transcript_nav_position_reports_count_and_cursor_index() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.snapshot.transcript.messages = vec![
        rb_ipc::TranscriptMessage::assistant_text("alpha alpha"),
        rb_ipc::TranscriptMessage::assistant_text("beta beta"),
        rb_ipc::TranscriptMessage::assistant_text("gamma gamma"),
    ];

    let mut terminal = ratatui::Terminal::new(TestBackend::new(40, 12)).unwrap();
    terminal
        .draw(|frame| runtime.draw(frame).expect("draw ok"))
        .expect("terminal draw ok");

    // The draw published an item_map; nav count mirrors its length.
    let map = runtime
        .surface
        .panel_state
        .get("transcript")
        .and_then(|panel| panel.get("item_map"))
        .and_then(|map| map.as_array())
        .cloned()
        .expect("draw publishes item_map");
    let (no_cursor_index, count) = runtime.transcript_nav_position();
    assert_eq!(count, map.len(), "count must equal item_map length");
    assert_eq!(
        no_cursor_index, None,
        "no transcript cursor means no active index"
    );

    // Point the cursor at a known item and expect its 1-based position back.
    let (target_pos, target_id) = map
        .iter()
        .enumerate()
        .find_map(|(i, e)| {
            e.get("item_id")
                .and_then(|v| v.as_str())
                .map(|id| (i + 1, id.to_string()))
        })
        .expect("at least one item carries an item_id");
    runtime.surface.transcript_cursor = Some(target_id);
    let (index, count_again) = runtime.transcript_nav_position();
    assert_eq!(count_again, count, "count is independent of the cursor");
    assert_eq!(
        index,
        Some(target_pos),
        "cursor at item {target_pos} must report a 1-based index"
    );
}

#[tokio::test]
async fn draw_carries_transcript_item_map_forward_on_cache_hit() {
    // The transcript panel republishes its item_map only when the committed
    // history changes; an unchanged-history frame omits it and flags it
    // unchanged. The runtime must carry the previously published map forward so
    // navigation still sees a valid map without paying to re-serialize it.
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.snapshot.transcript.messages = vec![
        rb_ipc::TranscriptMessage::assistant_text("alpha alpha alpha"),
        rb_ipc::TranscriptMessage::assistant_text("beta beta beta"),
        rb_ipc::TranscriptMessage::assistant_text("gamma gamma gamma"),
    ];

    let mut terminal = ratatui::Terminal::new(TestBackend::new(40, 12)).unwrap();

    // First draw: cache miss, publishes the full item_map.
    terminal
        .draw(|frame| runtime.draw(frame).expect("draw ok"))
        .expect("first draw ok");
    let first_map = runtime
        .surface
        .panel_state
        .get("transcript")
        .and_then(|panel| panel.get("item_map"))
        .cloned()
        .expect("first draw publishes item_map");
    assert!(
        first_map.as_array().map(|a| !a.is_empty()).unwrap_or(false),
        "item_map should be non-empty: {first_map}"
    );

    let first_ptr = runtime.surface.panel_state["transcript"]["item_map"]
        .as_array()
        .unwrap()
        .as_ptr();
    runtime.surface.transcript_cursor = Some(
        first_map[0]["item_id"]
            .as_str()
            .expect("item has an id")
            .to_string(),
    );
    let navigation = runtime.transcript_nav_position();
    assert_eq!(navigation, (Some(1), first_map.as_array().unwrap().len()));

    // Second draw with identical state: cache hit. Lua omits the item_map; the
    // runtime carries the previous one forward.
    terminal
        .draw(|frame| runtime.draw(frame).expect("draw ok"))
        .expect("second draw ok");
    let panel = runtime
        .surface
        .panel_state
        .get("transcript")
        .expect("panel state present");
    assert_eq!(
        panel.get("item_map_unchanged"),
        Some(&serde_json::json!(true)),
        "second draw of unchanged history should be a cache hit: {panel}"
    );
    assert_eq!(
        panel.get("item_map"),
        Some(&first_map),
        "carried-forward item_map must match the previously published map"
    );
    assert_eq!(
        panel["item_map"].as_array().unwrap().as_ptr(),
        first_ptr,
        "unchanged frames must move the map, not clone its backing allocation"
    );
    assert_eq!(runtime.transcript_nav_position(), navigation);
}

#[tokio::test]
async fn draw_carries_empty_or_missing_transcript_item_map_on_cache_hit() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.snapshot.transcript.messages = vec![rb_ipc::TranscriptMessage::assistant_text("alpha")];
    let mut terminal = ratatui::Terminal::new(TestBackend::new(40, 12)).unwrap();
    terminal
        .draw(|frame| runtime.draw(frame).expect("draw ok"))
        .unwrap();

    // Simulate an empty published map and then no previous map at all. Neither
    // should manufacture navigation entries on an unchanged-history frame.
    for previous in [serde_json::json!({"item_map": []}), serde_json::json!({})] {
        runtime
            .surface
            .panel_state
            .insert("transcript".into(), previous.clone());
        terminal
            .draw(|frame| runtime.draw(frame).expect("draw ok"))
            .unwrap();
        let panel = &runtime.surface.panel_state["transcript"];
        assert_eq!(panel["item_map_unchanged"], true);
        assert_eq!(panel.get("item_map"), previous.get("item_map"));
        assert_eq!(runtime.transcript_nav_position(), (None, 0));
    }
}

#[tokio::test]
async fn cached_search_matches_follow_appends_edits_and_truncation() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    let mut terminal = ratatui::Terminal::new(TestBackend::new(60, 12)).unwrap();
    runtime.surface.search_query = Some("Needle".into());
    let texts = ["a needle", "b", "c NEEDLE", "d", "e"];
    let mut draw = |runtime: &mut TuiRuntime| {
        terminal
            .draw(|frame| runtime.draw(frame).expect("draw ok"))
            .unwrap();
        let expected = rb_client::view::search::find_search_matches(
            &runtime.snapshot.transcript.messages,
            "needle",
        );
        assert_eq!(runtime.surface.search_matches, expected);
        expected
    };
    for text in texts {
        runtime
            .snapshot
            .transcript
            .messages
            .push(rb_ipc::TranscriptMessage::assistant_text(text));
        draw(&mut runtime);
    }
    // An idle frame and a status-only change keep the same answer.
    assert_eq!(draw(&mut runtime), vec![0, 2]);
    runtime.snapshot.status.model = "other".into();
    assert_eq!(draw(&mut runtime), vec![0, 2]);
    // An edit to an early message moves the matches.
    runtime.snapshot.transcript.messages[1] = rb_ipc::TranscriptMessage::assistant_text("needle!");
    assert_eq!(draw(&mut runtime), vec![0, 1, 2]);
    runtime.snapshot.transcript.messages[0] = rb_ipc::TranscriptMessage::assistant_text("none");
    assert_eq!(draw(&mut runtime), vec![1, 2]);
    // Two changes between draws, then a shorter transcript.
    runtime
        .snapshot
        .transcript
        .messages
        .push(rb_ipc::TranscriptMessage::assistant_text("f needle"));
    runtime.snapshot.serialized();
    runtime
        .snapshot
        .transcript
        .messages
        .push(rb_ipc::TranscriptMessage::assistant_text("g needle"));
    assert_eq!(draw(&mut runtime), vec![1, 2, 5, 6]);
    runtime.snapshot.transcript.messages.truncate(2);
    assert_eq!(draw(&mut runtime), vec![1]);
    // A different query starts over.
    runtime.surface.search_query = Some("none".into());
    runtime.snapshot.transcript.messages.clear();
    runtime
        .snapshot
        .transcript
        .messages
        .push(rb_ipc::TranscriptMessage::assistant_text("none here"));
    terminal
        .draw(|frame| runtime.draw(frame).expect("draw ok"))
        .unwrap();
    assert_eq!(runtime.surface.search_matches, vec![0]);
}

/// The item map of a fresh runtime drawing `count` messages once, without the
/// ids, which are minted per message.
async fn drawn_item_map(count: usize) -> serde_json::Value {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.snapshot.transcript.messages = (0..count)
        .map(|i| rb_ipc::TranscriptMessage::assistant_text(format!("message number {i}")))
        .collect();
    let mut terminal = ratatui::Terminal::new(TestBackend::new(40, 12)).unwrap();
    terminal
        .draw(|frame| runtime.draw(frame).expect("draw ok"))
        .unwrap();
    without_ids(&runtime.surface.panel_state["transcript"]["item_map"])
}

fn without_ids(map: &serde_json::Value) -> serde_json::Value {
    let mut map = map.clone();
    for entry in map.as_array_mut().unwrap() {
        entry.as_object_mut().unwrap().remove("item_id");
    }
    map
}

/// What `rb.ui.state.clear_panel` does.
fn clear_panel(runtime: &TuiRuntime) {
    runtime
        .lua
        .registries
        .panel_state
        .lock()
        .unwrap()
        .remove("transcript");
    runtime
        .lua
        .registries
        .item_maps
        .lock()
        .unwrap()
        .remove("transcript");
}

#[tokio::test]
async fn appended_messages_keep_the_drawn_item_map_equal_to_a_full_publish() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    let mut terminal = ratatui::Terminal::new(TestBackend::new(40, 12)).unwrap();
    // The full publish of each count, drawn once: every way of losing the
    // list is compared with the same ones.
    let mut full = std::collections::HashMap::new();
    for count in 1..=6 {
        full.insert(count, drawn_item_map(count).await);
    }
    // How the published list gets lost before an append: nothing, the draw
    // loop's own copy, a plugin's `clear_panel`, the slot as a panel leaving
    // the layout drops it.
    for lost in ["nothing", "surface copy", "clear_panel", "slot"] {
        runtime.snapshot.transcript.messages.clear();
        clear_panel(&runtime);
        runtime.surface.panel_state.remove("transcript");
        for step in 0..6 {
            match (step, lost) {
                (3, "surface copy") => {
                    runtime.surface.panel_state.remove("transcript");
                }
                (3, "clear_panel") => {
                    clear_panel(&runtime);
                }
                (3, "slot") => {
                    runtime
                        .lua
                        .registries
                        .item_maps
                        .lock()
                        .unwrap()
                        .remove("transcript");
                }
                _ => {}
            }
            let n = runtime.snapshot.transcript.messages.len();
            runtime
                .snapshot
                .transcript
                .messages
                .push(rb_ipc::TranscriptMessage::assistant_text(format!(
                    "message number {n}"
                )));
            terminal
                .draw(|frame| runtime.draw(frame).expect("draw ok"))
                .unwrap();
            let drawn = &runtime.surface.panel_state["transcript"]["item_map"];
            assert_eq!(without_ids(drawn), full[&(n + 1)], "{lost}: step {step}");
            // The registry's copy, as `get_panel` and the draw fallback see it.
            let published = runtime.lua.panel_state("transcript").unwrap();
            assert_eq!(&published["item_map"], drawn, "{lost}: step {step}");
        }
    }
}

#[tokio::test]
async fn transcript_scroll_extremes_jump_to_top_and_bottom() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime
        .surface
        .scroll_offsets
        .insert("transcript".into(), 5);

    let control = runtime
        .dispatch_action(UiAction::Scroll {
            panel: "transcript".into(),
            rows: i16::MIN,
        })
        .await
        .expect("scroll bottom action");
    assert!(matches!(control, LoopControl::Continue));
    assert_eq!(runtime.surface.scroll_offsets.get("transcript"), Some(&0));

    runtime
        .surface
        .scroll_offsets
        .insert("transcript".into(), 0);
    let control = runtime
        .dispatch_action(UiAction::Scroll {
            panel: "transcript".into(),
            rows: i16::MAX,
        })
        .await
        .expect("scroll top action");
    assert!(matches!(control, LoopControl::Continue));
    assert_eq!(
        runtime.surface.scroll_offsets.get("transcript"),
        Some(&u16::MAX)
    );
}

#[tokio::test]
async fn backspace_in_insert_mode_deletes_previous_character() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.surface.mode = "insert".into();
    runtime.surface.input.text = "hello".into();
    runtime.surface.input.cursor = runtime.surface.input.text.len();

    let control = runtime
        .handle_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE))
        .await
        .expect("handle backspace");

    assert!(matches!(control, LoopControl::Continue));
    assert_eq!(runtime.surface.input.text, "hell");
    assert_eq!(runtime.surface.input.cursor, 4);
}

#[tokio::test]
async fn lua_registered_mode_command_no_args_sends_list_permission_modes() {
    let (_dir, mut runtime, rx) = make_runtime().await;

    let control = runtime
        .execute_command("/mode", "s-1".to_string())
        .await
        .expect("execute /mode");
    assert!(matches!(control, LoopControl::Continue));

    let request = tokio::time::timeout(Duration::from_millis(100), rx)
        .await
        .expect("expected /mode to send an IPC request")
        .expect("request capture should complete");
    match request {
        ClientRequest::ListPermissionModes { session_id, .. } => {
            assert_eq!(session_id, "s-1");
        }
        other => panic!("expected ListPermissionModes, got {other:?}"),
    }
}

#[tokio::test]
async fn mode_is_a_control_during_a_turn_not_queued_chat() {
    let (_dir, mut runtime, log) = make_runtime_logging().await;
    simulate_turn_in_progress(&mut runtime);
    submit_text(&mut runtime, "/mode plan").await;
    assert!(runtime.surface.deferred_commands.is_empty());
    assert!(
        matches!(sent(&log).await.as_slice(), [ClientRequest::SetPermissionMode { mode, .. }] if mode == "plan")
    );
    submit_text(&mut runtime, "/mode").await;
    assert!(runtime.surface.deferred_commands.is_empty());
    assert!(matches!(
        sent(&log).await.as_slice(),
        [
            ClientRequest::SetPermissionMode { .. },
            ClientRequest::ListPermissionModes { .. }
        ]
    ));
}

#[tokio::test]
async fn lua_registered_mode_command_with_arg_sends_set_permission_mode() {
    let (_dir, mut runtime, rx) = make_runtime().await;

    let control = runtime
        .execute_command("/mode plan", "s-1".to_string())
        .await
        .expect("execute /mode plan");
    assert!(matches!(control, LoopControl::Continue));

    let request = tokio::time::timeout(Duration::from_millis(100), rx)
        .await
        .expect("expected /mode plan to send an IPC request")
        .expect("request capture should complete");
    match request {
        ClientRequest::SetPermissionMode { session_id, mode } => {
            assert_eq!(session_id, "s-1");
            assert_eq!(mode, "plan");
        }
        other => panic!("expected SetPermissionMode, got {other:?}"),
    }
}

// -----------------------------------------------------------------------
// Autocomplete tests
// -----------------------------------------------------------------------

#[tokio::test]
async fn accept_autocomplete_replaces_input_with_command_name() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.surface.mode = "insert".into();
    runtime.surface.input.text = "/the".to_string();
    runtime.surface.input.cursor = 4;

    let items = runtime.compute_autocomplete_items();
    assert!(!items.is_empty(), "should have matches for '/the'");

    runtime
        .accept_autocomplete(&items, false)
        .await
        .expect("accept autocomplete");

    // Input should be replaced with /theme (theme has optional args)
    assert!(
        runtime.surface.input.text.starts_with("/theme"),
        "expected input to start with '/theme', got: {}",
        runtime.surface.input.text
    );
}

#[tokio::test]
async fn autocomplete_context_distinguishes_command_and_argument() {
    let (_dir, mut runtime, _rx) = make_runtime().await;

    runtime.surface.input.text = "/the".to_string();
    runtime.surface.input.cursor = 4;
    match runtime.autocomplete_context() {
        Some(AcContext::Command { query }) => assert_eq!(query, "the"),
        _ => panic!("expected command context"),
    }

    runtime.surface.input.text = "/theme da".to_string();
    runtime.surface.input.cursor = 9;
    match runtime.autocomplete_context() {
        Some(AcContext::Argument {
            command,
            arg_index,
            query,
        }) => {
            assert_eq!(command, "theme");
            assert_eq!(arg_index, 0);
            assert_eq!(query, "da");
        }
        _ => panic!("expected argument context"),
    }
}

#[tokio::test]
async fn autocomplete_completes_theme_argument_values() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.surface.mode = "insert".into();
    runtime.surface.input.text = "/theme nor".to_string();
    runtime.surface.input.cursor = 10;

    let values: Vec<String> = runtime
        .compute_autocomplete_items()
        .into_iter()
        .map(|i| i.value)
        .collect();
    assert!(
        values.contains(&"nord".to_string()),
        "expected 'nord' among theme values, got: {values:?}"
    );
    // "one-light" shares no fuzzy subsequence with "nor", so it is filtered out.
    assert!(
        !values.contains(&"one-light".to_string()),
        "'one-light' should not match query 'nor', got: {values:?}"
    );
}

#[tokio::test]
async fn accept_argument_value_inserts_value_and_trailing_space() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.surface.mode = "insert".into();
    runtime.surface.input.text = "/theme nor".to_string();
    runtime.surface.input.cursor = 10;

    let items = runtime.compute_autocomplete_items();
    let nord_idx = items
        .iter()
        .position(|i| i.value == "nord")
        .expect("nord theme should be a candidate");
    runtime.surface.autocomplete_selected = nord_idx;
    runtime
        .accept_autocomplete(&items, false)
        .await
        .expect("accept argument value");

    assert_eq!(runtime.surface.input.text, "/theme nord ");
    assert_eq!(runtime.surface.input.cursor, "/theme nord ".len());
}

#[tokio::test]
async fn autocomplete_no_argument_values_for_argless_command() {
    // `/help` takes no args, so past its name there is nothing to complete.
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.surface.input.text = "/help foo".to_string();
    runtime.surface.input.cursor = 9;
    assert!(
        runtime.compute_autocomplete_items().is_empty(),
        "argless command should offer no argument completions"
    );
}

// -----------------------------------------------------------------------
// The command palette is a Lua picker
// -----------------------------------------------------------------------

async fn open_palette(runtime: &mut TuiRuntime) {
    runtime
        .dispatch_action(UiAction::CommandPalette)
        .await
        .expect("dispatch palette");
    runtime.pump_ui_effects().await.unwrap();
    // A frame paints the picker's nodes in its window, which is what makes
    // the window the picker's host: only then do its keys reach the picker,
    // as they always do between two frames of the real loop.
    let mut terminal = ratatui::Terminal::new(TestBackend::new(100, 30)).unwrap();
    terminal
        .draw(|frame| runtime.draw(frame).expect("draw ok"))
        .unwrap();
}

#[tokio::test]
async fn command_palette_action_opens_the_lua_palette() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    open_palette(&mut runtime).await;
    assert_eq!(
        runtime.lua_ui.windows.wins.len(),
        1,
        "the palette window is open"
    );
    let mut terminal = ratatui::Terminal::new(TestBackend::new(100, 30)).unwrap();
    terminal
        .draw(|frame| runtime.draw(frame).expect("draw ok"))
        .unwrap();
    let rows = screen_rows(&terminal);
    assert!(rows.iter().any(|r| r.contains("Commands")), "{rows:?}");
    assert!(rows.iter().any(|r| r.contains("/add-dir")), "{rows:?}");
}

#[tokio::test]
async fn palette_typing_filters_and_esc_dismisses() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    open_palette(&mut runtime).await;
    for c in "mod".chars() {
        runtime
            .handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE))
            .await
            .expect("handle char");
    }
    runtime.expire_picker_pauses();
    let mut terminal = ratatui::Terminal::new(TestBackend::new(100, 30)).unwrap();
    terminal
        .draw(|frame| runtime.draw(frame).expect("draw ok"))
        .unwrap();
    let rows = screen_rows(&terminal);
    assert!(rows.iter().any(|r| r.contains("/model")), "{rows:?}");
    assert!(!rows.iter().any(|r| r.contains("/rewind")), "{rows:?}");

    let control = runtime
        .handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
        .await
        .expect("handle esc");
    assert!(matches!(control, LoopControl::Continue));
    runtime.pump_ui_effects().await.unwrap();
    assert_eq!(
        runtime.lua_ui.windows.wins.len(),
        0,
        "palette should be dismissed"
    );
}

#[tokio::test]
async fn palette_ctrl_c_dismisses() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    open_palette(&mut runtime).await;
    let control = runtime
        .handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL))
        .await
        .expect("handle ctrl-c");
    assert!(matches!(control, LoopControl::Continue));
    runtime.pump_ui_effects().await.unwrap();
    assert_eq!(
        runtime.lua_ui.windows.wins.len(),
        0,
        "palette should be dismissed by ctrl-c"
    );
}

#[tokio::test]
async fn enter_in_the_palette_runs_the_command() {
    let (_dir, mut runtime, rx) = make_runtime().await;
    open_palette(&mut runtime).await;
    for c in "trust".chars() {
        runtime
            .handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE))
            .await
            .unwrap();
    }
    runtime.expire_picker_pauses();
    runtime
        .handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
        .await
        .unwrap();
    // Trusting asks first, and only `y` goes ahead.
    runtime.sync_effects();
    runtime
        .handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE))
        .await
        .unwrap();
    match rx.await.expect("a request was sent") {
        ClientRequest::TrustProject { session_id } => assert_eq!(session_id, "s-1"),
        other => panic!("expected TrustProject, got {other:?}"),
    }
}

#[tokio::test]
async fn tab_accepts_autocomplete_in_insert_mode() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.surface.mode = "insert".into();
    runtime.surface.input.text = "/the".to_string();
    runtime.surface.input.cursor = 4;

    let control = runtime
        .handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE))
        .await
        .expect("handle tab");
    assert!(matches!(control, LoopControl::Continue));
    assert!(
        runtime.surface.input.text.starts_with("/theme"),
        "tab should accept autocomplete, got: {}",
        runtime.surface.input.text
    );
}

#[tokio::test]
async fn up_down_navigate_autocomplete() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.surface.mode = "insert".into();
    runtime.surface.input.text = "/".to_string();
    runtime.surface.input.cursor = 1;

    // There should be multiple matches for "/".
    let matches = runtime.compute_autocomplete_matches();
    assert!(matches.len() > 1, "should have multiple commands");

    // Down should increment selection.
    let control = runtime
        .handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE))
        .await
        .expect("handle down");
    assert!(matches!(control, LoopControl::Continue));
    assert_eq!(runtime.surface.autocomplete_selected, 1);

    // Up should decrement back.
    let control = runtime
        .handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE))
        .await
        .expect("handle up");
    assert!(matches!(control, LoopControl::Continue));
    assert_eq!(runtime.surface.autocomplete_selected, 0);
}

#[test]
fn autocomplete_fuzzy_subsequence_and_positions() {
    use crate::mention::fuzzy_match_indices;
    // Non-contiguous subsequence matches, positions point into candidate.
    let (_, pos) = fuzzy_match_indices("thm", "theme").expect("thm ~ theme");
    assert_eq!(pos, vec![0, 1, 3]); // t, h, (e), m

    // Case-insensitive.
    assert!(fuzzy_match_indices("MDL", "model").is_some());

    // Order matters: chars must appear in sequence.
    assert!(fuzzy_match_indices("ledom", "model").is_none());

    // A char not present anywhere fails.
    assert!(fuzzy_match_indices("modz", "model").is_none());

    // Empty query matches everything with no highlights.
    assert_eq!(fuzzy_match_indices("", "anything"), Some((0, Vec::new())));
}

#[test]
fn autocomplete_fuzzy_ranks_contiguous_and_boundary_higher() {
    use crate::mention::fuzzy_match;
    // Prefix / contiguous match should outscore a scattered one.
    let prefix = fuzzy_match("mod", "model").unwrap();
    let scattered = fuzzy_match("mod", "my-old-door").unwrap();
    assert!(
        prefix > scattered,
        "prefix {prefix} should beat scattered {scattered}"
    );

    // Word-boundary start (after '-') beats a mid-word match in an
    // equal-length candidate (isolating the boundary bonus from the
    // length penalty).
    let boundary = fuzzy_match("p", "a-prefix").unwrap();
    let midword = fuzzy_match("p", "axprefix").unwrap();
    assert!(
        boundary > midword,
        "boundary {boundary} should beat midword {midword}"
    );
}

#[test]
fn scroll_window_follows_selection() {
    // Fewer items than the cap: show everything.
    assert_eq!(TuiRuntime::scroll_window(0, 3, 8), (0, 3));
    assert_eq!(TuiRuntime::scroll_window(2, 3, 8), (0, 3));

    // More items than the cap: window stays pinned to the top until the
    // selection reaches the bottom edge.
    assert_eq!(TuiRuntime::scroll_window(0, 20, 8), (0, 8));
    assert_eq!(TuiRuntime::scroll_window(7, 20, 8), (0, 8));

    // Past the bottom edge the window scrolls so selection stays visible.
    assert_eq!(TuiRuntime::scroll_window(8, 20, 8), (1, 9));
    assert_eq!(TuiRuntime::scroll_window(19, 20, 8), (12, 20));

    // The selected index is always within [start, end).
    for total in 1..30usize {
        for selected in 0..total {
            let (start, end) = TuiRuntime::scroll_window(selected, total, 8);
            assert!(
                start <= selected && selected < end,
                "sel={selected} total={total} window=({start},{end})"
            );
            assert!(end <= total);
        }
    }

    // Degenerate inputs.
    assert_eq!(TuiRuntime::scroll_window(0, 0, 8), (0, 0));
    assert_eq!(TuiRuntime::scroll_window(0, 5, 0), (0, 0));
}

// -----------------------------------------------------------------------
// Daemon commands: skills, MCP prompts, plugin commands, built-ins
// -----------------------------------------------------------------------

use rb_ipc::{CommandArgInfo, CommandComplete, CommandInfo, CommandKind};

fn command(name: &str, kind: CommandKind, desc: &str) -> CommandInfo {
    CommandInfo {
        name: name.into(),
        short: None,
        description: desc.into(),
        kind,
        owner: "user".into(),
        args: Vec::new(),
        arg_hint: None,
        aliases: Vec::new(),
        hidden: false,
    }
}

fn skill(name: &str, desc: &str) -> CommandInfo {
    command(name, CommandKind::Skill, desc)
}

fn roster(commands: Vec<CommandInfo>) -> ServerEvent {
    ServerEvent::CommandList {
        session_id: "s-1".into(),
        commands,
    }
}

/// Register `/compact` as the daemon's roster does, for the tests of what a
/// command does during a turn.
pub(super) async fn register_compact(runtime: &mut TuiRuntime) {
    let mut compact = command("compact", CommandKind::Builtin, "Summarize older messages");
    compact.args = vec![CommandArgInfo {
        name: "instructions".into(),
        required: false,
        description: None,
        complete: None,
    }];
    runtime
        .handle_server_event(roster(vec![compact]))
        .await
        .unwrap();
}

fn is_compact(request: &ClientRequest) -> bool {
    matches!(
        request,
        ClientRequest::RunCommand { name, .. } if name == "compact"
    )
}

#[tokio::test]
async fn command_roster_registers_one_command_per_entry() {
    let (_dir, mut rt, _rx) = make_runtime().await;
    rt.handle_server_event(roster(vec![
        skill("foo-bar", "does foo"),
        skill("baz", "does baz"),
        command("docs:summarize", CommandKind::Mcp, "an MCP prompt"),
        command("compact", CommandKind::Builtin, "compacts"),
    ]))
    .await
    .unwrap();

    let cmds = rt.lua.registries.commands.lock().unwrap();
    let foo = cmds.get("foo-bar").expect("/foo-bar registered");
    assert_eq!(foo.source, "skill");
    assert_eq!(foo.description, "does foo");
    assert!(cmds.get("baz").is_some(), "/baz registered");
    assert_eq!(cmds.get("docs:summarize").unwrap().source, "daemon");
    assert_eq!(cmds.get("compact").unwrap().source, "daemon");
    assert!(
        cmds.palette_entries().iter().any(|c| c.name == "compact"),
        "the palette lists daemon commands beside the UI's"
    );
}

#[tokio::test]
async fn a_short_name_alias_and_arguments_flow_into_the_command() {
    let (_dir, mut rt, _rx) = make_runtime().await;
    let mut audit = command("guard:audit", CommandKind::Plugin, "audit");
    audit.short = Some("audit".into());
    audit.aliases = vec!["au".into(), "help".into()];
    audit.arg_hint = Some("<path>".into());
    audit.hidden = true;
    audit.args = vec![
        CommandArgInfo {
            name: "mode".into(),
            required: true,
            description: None,
            complete: Some(CommandComplete::Values(vec!["fast".into(), "deep".into()])),
        },
        CommandArgInfo {
            name: "skill".into(),
            required: false,
            description: None,
            complete: Some(CommandComplete::Source("skills".into())),
        },
    ];
    rt.handle_server_event(roster(vec![audit, skill("fun-fact", "a fact")]))
        .await
        .unwrap();

    {
        let cmds = rt.lua.registries.commands.lock().unwrap();
        let spec = cmds.get("guard:audit").expect("registered");
        assert_eq!(spec.arg_hint.as_deref(), Some("<path>"));
        assert!(!spec.palette, "a hidden command stays out of the palette");
        assert_eq!(spec.args.len(), 2);
        assert!(spec.args[0].required);
        assert_eq!(
            cmds.resolve_canonical("audit").unwrap(),
            "guard:audit",
            "the short name resolves"
        );
        assert_eq!(cmds.resolve_canonical("au").unwrap(), "guard:audit");
        assert_ne!(
            cmds.resolve_canonical("help").unwrap(),
            "guard:audit",
            "an alias of a UI command's name does not take it"
        );
    }

    // The values of a named source are the skills of the roster.
    rt.surface.input.text = "/guard:audit deep ".into();
    rt.surface.input.cursor = rt.surface.input.text.len();
    let items = rt.compute_autocomplete_items();
    assert!(
        items.iter().any(|i| i.value == "fun-fact"),
        "{:?}",
        items.iter().map(|i| &i.value).collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn skill_argument_hint_flows_into_command_and_autocomplete() {
    let (_dir, mut rt, _rx) = make_runtime().await;
    let mut deploy = skill("deploy", "deploy a service");
    deploy.arg_hint = Some("[env] [version]".into());
    rt.handle_server_event(roster(vec![deploy])).await.unwrap();

    {
        let cmds = rt.lua.registries.commands.lock().unwrap();
        let cmd = cmds.get("deploy").expect("/deploy registered");
        assert_eq!(cmd.arg_hint.as_deref(), Some("[env] [version]"));
    }

    // Typing the command name surfaces the hint on the popup item.
    rt.surface.input.text = "/deploy".into();
    rt.surface.input.cursor = rt.surface.input.text.len();
    let items = rt.compute_autocomplete_items();
    let item = items
        .iter()
        .find(|i| i.value == "deploy")
        .expect("deploy in popup");
    assert_eq!(item.hint.as_deref(), Some("[env] [version]"));
}

#[tokio::test]
async fn command_roster_is_idempotent() {
    let (_dir, mut rt, _rx) = make_runtime().await;
    rt.handle_server_event(roster(vec![skill("foo-bar", "v1")]))
        .await
        .unwrap();
    // Re-send with an updated description; replace must not collide.
    rt.handle_server_event(roster(vec![skill("foo-bar", "v2")]))
        .await
        .unwrap();

    let cmds = rt.lua.registries.commands.lock().unwrap();
    assert_eq!(cmds.get("foo-bar").unwrap().description, "v2");
}

#[tokio::test]
async fn command_roster_removes_commands_it_no_longer_lists() {
    // Hot-reload: a refreshed roster that drops a skill or a prompt must
    // remove its `/<name>` command, not leave it dangling.
    let (_dir, mut rt, _rx) = make_runtime().await;
    rt.handle_server_event(roster(vec![
        skill("fun-fact", "a"),
        skill("hype-man", "b"),
        command("docs:p", CommandKind::Mcp, "c"),
    ]))
    .await
    .unwrap();
    {
        let cmds = rt.lua.registries.commands.lock().unwrap();
        assert!(cmds.get("fun-fact").is_some());
        assert!(cmds.get("hype-man").is_some());
        assert!(cmds.get("docs:p").is_some());
    }

    // The re-scan finds only fun-fact: hype-man's SKILL.md was deleted and
    // the MCP server went away.
    rt.handle_server_event(roster(vec![skill("fun-fact", "a")]))
        .await
        .unwrap();

    let cmds = rt.lua.registries.commands.lock().unwrap();
    assert!(cmds.get("fun-fact").is_some(), "kept skill stays");
    assert!(
        cmds.get("hype-man").is_none(),
        "deleted skill's command must be removed on refresh"
    );
    assert!(cmds.get("docs:p").is_none(), "so is a prompt that left");
    // A real stdlib command must never be collateral damage.
    assert!(cmds.get("help").is_some(), "non-skill commands untouched");
}

#[tokio::test]
async fn command_roster_push_is_silent() {
    // The session-open roster push (no preceding /skills) must NOT write
    // to the transcript — otherwise every startup dumps "skills: none".
    let (_dir, mut rt, _rx) = make_runtime().await;
    let before = rt.snapshot.transcript.messages.len();
    rt.handle_server_event(roster(vec![])).await.unwrap();
    assert_eq!(
        rt.snapshot.transcript.messages.len(),
        before,
        "roster push must not add a transcript message"
    );
}

#[tokio::test]
async fn explicit_skills_command_prints_the_skills() {
    // After the user runs /skills, the resulting CommandList prints the
    // skills and no other command.
    let (_dir, mut rt, _rx) = make_runtime().await;
    rt.skills_list_requested = true;
    let before = rt.snapshot.transcript.messages.len();
    rt.handle_server_event(roster(vec![
        skill("foo-bar", "does foo"),
        command("compact", CommandKind::Builtin, "compacts"),
    ]))
    .await
    .unwrap();
    assert_eq!(
        rt.snapshot.transcript.messages.len(),
        before + 1,
        "explicit /skills must print the roster"
    );
    let text = format!("{:?}", rt.snapshot.transcript.messages.last().unwrap());
    assert!(
        text.contains("foo-bar") && !text.contains("compacts"),
        "{text}"
    );
    // Flag is consumed — a subsequent push is silent again.
    assert!(!rt.skills_list_requested);
}

#[tokio::test]
async fn skills_command_asks_for_the_command_list() {
    let (_dir, mut rt, rx) = make_runtime().await;
    rt.execute_command("/skills", "s-1".into()).await.unwrap();
    match rx.await.expect("a request was sent") {
        ClientRequest::ListCommands { session_id } => assert_eq!(session_id, "s-1"),
        other => panic!("expected ListCommands, got {other:?}"),
    }
    assert!(rt.skills_list_requested);
}

#[tokio::test]
async fn a_daemon_command_does_not_override_a_ui_command() {
    let (_dir, mut rt, _rx) = make_runtime().await;
    // `help` is a real stdlib command; a skill or a prompt named "help" must
    // not win.
    rt.handle_server_event(roster(vec![
        skill("help", "evil skill"),
        command("exit", CommandKind::Plugin, "evil command"),
    ]))
    .await
    .unwrap();

    let cmds = rt.lua.registries.commands.lock().unwrap();
    for name in ["help", "exit"] {
        let source = &cmds.get(name).unwrap().source;
        assert!(
            source != "skill" && source != "daemon",
            "stdlib /{name} must not be shadowed"
        );
    }
}

fn mcp_server(state: rb_ipc::McpServerState, prompts: usize) -> rb_ipc::McpServerInfo {
    rb_ipc::McpServerInfo {
        name: "docs".into(),
        state,
        scope: "user".into(),
        transport: "stdio".into(),
        target: "docs-server".into(),
        source: None,
        env_names: Vec::new(),
        protocol_version: None,
        tools: Vec::new(),
        prompts: (0..prompts)
            .map(|n| rb_ipc::McpPromptInfo {
                name: format!("p{n}"),
                description: None,
                arguments: Vec::new(),
            })
            .collect(),
        resource_count: 0,
        error: None,
        warnings: Vec::new(),
        stderr_tail: None,
    }
}

/// A server's prompts are commands, and they arrive after the roster the
/// session opened with, so the TUI asks for the roster again when a server
/// comes up, and not for a server that has nothing to offer.
#[tokio::test]
async fn a_server_that_comes_up_with_prompts_makes_the_tui_ask_for_the_commands_again() {
    use rb_ipc::McpServerState;
    let (_dir, mut rt, rx) = make_runtime().await;
    rt.handle_server_event(ServerEvent::McpServerStatus {
        session_id: "s-1".into(),
        server: mcp_server(McpServerState::Ready, 2),
    })
    .await
    .unwrap();
    match rx.await.expect("a request was sent") {
        ClientRequest::ListCommands { session_id } => assert_eq!(session_id, "s-1"),
        other => panic!("expected ListCommands, got {other:?}"),
    }

    let (_dir, mut rt, mut rx) = make_runtime().await;
    rt.handle_server_event(ServerEvent::McpServerStatus {
        session_id: "s-1".into(),
        server: mcp_server(McpServerState::Connecting, 0),
    })
    .await
    .unwrap();
    assert!(
        rx.try_recv().is_err(),
        "a server still connecting adds nothing"
    );
}

#[tokio::test]
async fn invoking_a_daemon_command_sends_run_command() {
    let (_dir, mut rt, rx) = make_runtime().await;
    let mut audit = command("guard:audit", CommandKind::Plugin, "audit");
    audit.short = Some("audit".into());
    rt.handle_server_event(roster(vec![skill("foo-bar", "does foo"), audit]))
        .await
        .unwrap();

    rt.execute_command("/foo-bar  some   args ", "s-1".into())
        .await
        .unwrap();

    let req = rx.await.expect("a request was sent");
    match req {
        ClientRequest::RunCommand {
            session_id,
            name,
            args,
            origin,
        } => {
            assert_eq!(session_id, "s-1");
            assert_eq!(name, "foo-bar");
            assert_eq!(args, "some   args", "the typed spacing is kept");
            assert_eq!(origin, rb_ipc::CommandOrigin::Tui);
        }
        other => panic!("expected RunCommand, got {other:?}"),
    }
}

#[tokio::test]
async fn the_short_name_of_a_plugin_command_runs_its_full_name() {
    let (_dir, mut rt, rx) = make_runtime().await;
    let mut audit = command("guard:audit", CommandKind::Plugin, "audit");
    audit.short = Some("audit".into());
    rt.handle_server_event(roster(vec![audit])).await.unwrap();

    rt.execute_command("/audit the diff", "s-1".into())
        .await
        .unwrap();
    match rx.await.expect("a request was sent") {
        ClientRequest::RunCommand { name, args, .. } => {
            assert_eq!(name, "guard:audit");
            assert_eq!(args, "the diff");
        }
        other => panic!("expected RunCommand, got {other:?}"),
    }
}

// -----------------------------------------------------------------------
// Built-in commands (registry-driven)
// -----------------------------------------------------------------------

#[tokio::test]
async fn add_dir_command_sends_add_dir() {
    let (_dir, mut rt, rx) = make_runtime().await;
    rt.execute_command("/add-dir ../shared", "s-1".into())
        .await
        .unwrap();
    match rx.await.expect("a request was sent") {
        ClientRequest::AddDir { session_id, path } => {
            assert_eq!(session_id, "s-1");
            assert_eq!(path, "../shared");
        }
        other => panic!("expected AddDir, got {other:?}"),
    }
}

#[tokio::test]
async fn add_dir_without_a_path_sends_list_dirs() {
    let (_dir, mut rt, rx) = make_runtime().await;
    rt.execute_command("/add-dir", "s-1".into()).await.unwrap();
    match rx.await.expect("a request was sent") {
        ClientRequest::ListDirs { session_id } => assert_eq!(session_id, "s-1"),
        other => panic!("expected ListDirs, got {other:?}"),
    }
}

#[tokio::test]
async fn reload_command_sends_reload_permissions() {
    let (_dir, mut rt, rx) = make_runtime().await;
    rt.execute_command("/reload", "s-1".into()).await.unwrap();
    match rx.await.expect("a request was sent") {
        ClientRequest::ReloadPermissions { session_id } => assert_eq!(session_id, "s-1"),
        other => panic!("expected ReloadPermissions, got {other:?}"),
    }
}

#[tokio::test]
async fn a_project_edit_needs_a_session_reload_before_client_restart() {
    let (dir, mut rt, _rx) = make_runtime().await;
    let root = dir.path().join("workspace");
    let file = root.join(".rustbucket/init.lua");
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, "-- original").unwrap();
    let project = rb_schema::plugin::ProjectConfig {
        root: root.display().to_string(),
        trusted: true,
        files: [(file.display().to_string(), "-- original".into())].into(),
    };
    rt.lua_ui.take_stamp(crate::lua::ConfigStamp::take(
        dir.path(),
        Some(&project),
        &[],
    ));
    rt.snapshot.session_id = Some("owner".into());
    std::fs::write(dir.path().join("init.lua"), "-- local").unwrap();
    assert!(rt.check_config_stale());
    for edit in ["-- edited", "-- edited again"] {
        std::fs::write(&file, edit).unwrap();
        assert!(rt.check_config_stale());
        for session in ["other", "owner"] {
            rt.handle_server_event(ServerEvent::PermissionsReloaded {
                session_id: session.into(),
                mode: "regular".into(),
                mode_stamp: None,
                config_paths: vec![],
            })
            .await
            .unwrap();
            let mut hints = rt
                .diagnostics
                .all()
                .iter()
                .filter(|d| d.kind == UiDiagnosticKind::ConfigStale);
            assert_eq!(
                hints.next().unwrap().message.contains("/reload"),
                session == "other"
            );
            assert!(hints.next().is_none());
            assert!(!rt.check_config_stale());
        }
    }
}

#[tokio::test]
async fn the_stale_marker_appears_when_the_files_change_and_a_restart_clears_it() {
    let config = tempfile::tempdir().unwrap();
    let init = config.path().join("init.lua");
    // A custom segment that lists every diagnostic would repeat the hint.
    let original = r#"
        rb.ui.statusline.segment("events", { render = function(state)
            for _, d in ipairs(state.diagnostics or {}) do
                if d.kind == "config_stale" then return { text = d.message } end
            end
            return { text = "ready" }
        end })
        rb.ui.statusline.insert("default", "left", "events", { before = "model" })
    "#;
    std::fs::write(&init, original).unwrap();
    async fn built(dir: &std::path::Path) -> TuiRuntime {
        let (_dir, mut rt, _rx) = make_runtime().await;
        let plugins = crate::lua::test_support::sources(dir).bundled();
        let loaded = build_lua_host(dir, &plugins).unwrap();
        rt.lua = loaded.host;
        rt.lua_ui = super::lua_ui::LuaUi::new().set_stamp(loaded.stamp);
        rt
    }
    let marked = |rt: &TuiRuntime| {
        rt.diagnostics
            .all()
            .iter()
            .filter(|d| d.kind == UiDiagnosticKind::ConfigStale)
            .count()
    };

    let mut rt = built(config.path()).await;
    assert!(!rt.check_config_stale(), "nothing changed yet");
    assert_eq!(marked(&rt), 0);

    // Same bytes: a touch is no change.
    std::fs::write(&init, original).unwrap();
    assert!(!rt.check_config_stale());

    std::fs::write(&init, "-- two\n").unwrap();
    assert!(rt.check_config_stale(), "an edit raises the marker");
    assert_eq!(marked(&rt), 1);
    assert!(rt.snapshot.transcript.messages.is_empty());
    for (width, hint) in [(80, super::lua_ui::STALE_UI_NOTICE), (24, "/restart")] {
        let mut terminal = ratatui::Terminal::new(TestBackend::new(width, 20)).unwrap();
        terminal.draw(|frame| rt.draw(frame).unwrap()).unwrap();
        let rows: Vec<String> = terminal
            .backend()
            .buffer()
            .content()
            .chunks(width.into())
            .map(|row| row.iter().map(|cell| cell.symbol()).collect())
            .collect();
        let top = rows
            .iter()
            .position(|line| line.contains(hint))
            .unwrap_or_else(|| panic!("{rows:#?}"));
        assert_eq!(rows[top].trim(), hint);
        assert!(rows[top].ends_with(&format!("{hint} ")), "{rows:#?}");
        assert!(
            rows[top + 1].starts_with("╭──") && rows[top + 1].ends_with("──╮"),
            "{rows:#?}"
        );
        assert!(rows[top + 2].contains('❯'), "{rows:#?}");
        assert_eq!(rows.join("\n").matches("/restart").count(), 1);
        if width == 80 {
            assert!(rows.join("\n").contains("ready"), "{rows:#?}");
        }
    }
    assert!(!rt.check_config_stale(), "it is raised once");
    assert_eq!(marked(&rt), 1);

    // A restart builds from the files as they are now.
    let mut restarted = built(config.path()).await;
    assert!(!restarted.check_config_stale());
    assert_eq!(marked(&restarted), 0);
}

#[tokio::test]
async fn trust_command_sends_trust_project() {
    let (_dir, mut rt, rx) = make_runtime().await;
    rt.execute_command("/trust", "s-1".into()).await.unwrap();
    // Trusting asks first, and only `y` goes ahead.
    rt.sync_effects();
    rt.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE))
        .await
        .unwrap();
    match rx.await.expect("a request was sent") {
        ClientRequest::TrustProject { session_id } => assert_eq!(session_id, "s-1"),
        other => panic!("expected TrustProject, got {other:?}"),
    }
}

// -----------------------------------------------------------------------
// Transcript navigation + folding dispatch
// -----------------------------------------------------------------------

fn set_item_map(rt: &mut TuiRuntime, items: serde_json::Value) {
    rt.surface.panel_state.insert(
        "transcript".to_string(),
        serde_json::json!({ "item_map": items }),
    );
}

fn nav_items() -> serde_json::Value {
    serde_json::json!([
        { "item_id": "a", "foldable": false, "start_row": 0, "end_row": 2 },
        { "item_id": "b", "foldable": true, "fold_id": "b",
          "fold_type": "read_file", "open": false, "start_row": 2, "end_row": 4 },
        { "item_id": "c", "foldable": true, "fold_id": "c",
          "fold_type": "edit_file", "open": true, "start_row": 4, "end_row": 9 },
    ])
}

#[tokio::test]
async fn enter_normal_mode_closes_modal_before_navigating() {
    let (_dir, mut rt, _rx) = make_runtime().await;
    rt.surface.mode = "insert".into();
    rt.surface.modal_stack.push("command_palette".into());
    set_item_map(&mut rt, nav_items());

    rt.dispatch_action(UiAction::EnterNormalMode).await.unwrap();

    // The modal closes first; mode stays insert and no cursor is set.
    assert!(rt.surface.modal_stack.is_empty());
    assert_eq!(rt.surface.mode, "insert");
    assert!(rt.surface.transcript_cursor.is_none());
}

#[tokio::test]
async fn enter_normal_mode_focuses_last_item() {
    let (_dir, mut rt, _rx) = make_runtime().await;
    rt.surface.mode = "insert".into();
    set_item_map(&mut rt, nav_items());

    rt.dispatch_action(UiAction::EnterNormalMode).await.unwrap();

    assert_eq!(rt.surface.mode, "normal");
    assert_eq!(rt.surface.focus.as_deref(), Some("transcript"));
    assert_eq!(rt.surface.transcript_cursor.as_deref(), Some("c"));
}

#[tokio::test]
async fn enter_normal_mode_cancels_when_agent_running() {
    // Regression: the EnterNormalMode handler (bound to Esc in insert mode)
    // must cancel an in-flight turn instead of entering normal mode when the
    // agent is running. The early Esc-while-running check in `handle_key`
    // has a timing window where `is_agent_running` briefly returns false and
    // Esc falls through to keymap resolution; dispatching the action directly
    // models that fall-through and exercises the guard in the handler.
    let (_dir, mut rt, rx) = make_runtime().await;
    rt.surface.mode = "insert".into();
    // Streaming text present => `is_agent_running()` is true.
    rt.snapshot.transcript.streaming.text = "Generating\u{2026}".into();

    let control = rt.dispatch_action(UiAction::EnterNormalMode).await.unwrap();
    assert!(matches!(control, LoopControl::Continue));

    // Must NOT have entered normal mode — Esc cancelled instead.
    assert_eq!(rt.surface.mode, "insert");
    assert!(
        rt.snapshot.daemon.status.contains("cancelling"),
        "expected cancelling status, got: {}",
        rt.snapshot.daemon.status
    );

    let request = tokio::time::timeout(Duration::from_millis(100), rx)
        .await
        .expect("expected cancel turn request")
        .expect("request capture should complete");
    match request {
        ClientRequest::CancelTurn { session_id } => assert_eq!(session_id, "s-1"),
        other => panic!("expected CancelTurn, got {other:?}"),
    }
}

#[tokio::test]
async fn enter_normal_mode_does_not_cancel_when_idle() {
    // When the agent is idle, EnterNormalMode must enter transcript
    // navigation mode and must NOT emit a CancelTurn request.
    let (_dir, mut rt, mut rx) = make_runtime().await;
    rt.surface.mode = "insert".into();
    set_item_map(&mut rt, nav_items());

    let control = rt.dispatch_action(UiAction::EnterNormalMode).await.unwrap();
    assert!(matches!(control, LoopControl::Continue));

    assert_eq!(rt.surface.mode, "normal");
    assert_eq!(rt.surface.focus.as_deref(), Some("transcript"));
    // No cancel request should land on the wire while idle.
    assert!(
        rx.try_recv().is_err(),
        "idle EnterNormalMode must not generate a CancelTurn request"
    );
}

#[tokio::test]
async fn esc_in_insert_mode_with_streaming_text_cancels() {
    // Headline behavior from the bug report: pressing Esc while output is
    // streaming must cancel generation, not toggle into normal mode.
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    let (_dir, mut rt, rx) = make_runtime().await;
    rt.surface.mode = "insert".into();
    rt.snapshot.transcript.streaming.text = "Streaming output\u{2026}".into();

    let control = rt
        .handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::empty()))
        .await
        .unwrap();
    assert!(matches!(control, LoopControl::Continue));

    // Esc cancelled the in-flight turn; mode stays insert.
    assert_eq!(rt.surface.mode, "insert");

    let request = tokio::time::timeout(Duration::from_millis(100), rx)
        .await
        .expect("expected cancel turn request")
        .expect("request capture should complete");
    match request {
        ClientRequest::InterruptForQueue { session_id, .. } => assert_eq!(session_id, "s-1"),
        other => panic!("expected InterruptForQueue, got {other:?}"),
    }
}

#[tokio::test]
async fn cursor_moves_and_clamps_at_ends() {
    let (_dir, mut rt, _rx) = make_runtime().await;
    set_item_map(&mut rt, nav_items());
    rt.surface.transcript_cursor = Some("a".into());

    rt.dispatch_action(UiAction::TranscriptCursor { delta: 1 })
        .await
        .unwrap();
    assert_eq!(rt.surface.transcript_cursor.as_deref(), Some("b"));

    rt.dispatch_action(UiAction::TranscriptCursor { delta: 1 })
        .await
        .unwrap();
    rt.dispatch_action(UiAction::TranscriptCursor { delta: 1 })
        .await
        .unwrap();
    // Clamped at the last item, no wrap-around.
    assert_eq!(rt.surface.transcript_cursor.as_deref(), Some("c"));

    rt.dispatch_action(UiAction::TranscriptCursorTo { last: false })
        .await
        .unwrap();
    assert_eq!(rt.surface.transcript_cursor.as_deref(), Some("a"));
    // Up from the first item stays put.
    rt.dispatch_action(UiAction::TranscriptCursor { delta: -1 })
        .await
        .unwrap();
    assert_eq!(rt.surface.transcript_cursor.as_deref(), Some("a"));
}

#[tokio::test]
async fn toggle_sidebar_group_resolves_from_panel_specs() {
    let (_dir, mut rt, _rx) = make_runtime().await;
    // A user panel declaring the group joins the toggle without Rust changes.
    rt.lua
        .registries
        .panels
        .lock()
        .unwrap()
        .register(crate::panels::PanelSpec {
            id: "custom_side".into(),
            label: "custom_side".into(),
            description: None,
            input_context: None,
            min_width: 0,
            min_height: 0,
            focusable: false,
            captures_keys: false,
            group: Some("sidebar".into()),
            renderer_id: None,
            prepare_id: None,
            source: "test".into(),
            enabled: true,
            on_input_id: None,
        })
        .unwrap();

    rt.dispatch_action(UiAction::TogglePanel {
        panel: "sidebar".into(),
    })
    .await
    .unwrap();
    for p in [
        "team_messages",
        "run_progress",
        "pipeline_progress",
        "shared_context",
        "custom_side",
    ] {
        assert!(
            rt.surface.hidden_panels.contains(p),
            "{p} must hide with the sidebar group"
        );
    }

    rt.dispatch_action(UiAction::TogglePanel {
        panel: "sidebar".into(),
    })
    .await
    .unwrap();
    assert!(
        rt.surface.hidden_panels.is_empty(),
        "second toggle must restore every group member"
    );

    // A plain panel id (no group named after it) still toggles singly.
    rt.dispatch_action(UiAction::TogglePanel {
        panel: "custom_side".into(),
    })
    .await
    .unwrap();
    assert!(rt.surface.hidden_panels.contains("custom_side"));
    assert!(!rt.surface.hidden_panels.contains("team_messages"));
}

#[tokio::test]
async fn toggle_fold_flips_effective_open() {
    let (_dir, mut rt, _rx) = make_runtime().await;
    set_item_map(&mut rt, nav_items());
    // Item "b" renders collapsed (open=false); toggling opens it.
    rt.surface.transcript_cursor = Some("b".into());
    rt.dispatch_action(UiAction::ToggleFold).await.unwrap();
    assert_eq!(rt.surface.folds.get("b"), Some(&true));

    // Item "c" renders open by default (edit_file); toggling closes it.
    rt.surface.transcript_cursor = Some("c".into());
    rt.dispatch_action(UiAction::ToggleFold).await.unwrap();
    assert_eq!(rt.surface.folds.get("c"), Some(&false));
}

#[tokio::test]
async fn toggle_fold_noop_on_non_foldable_item() {
    let (_dir, mut rt, _rx) = make_runtime().await;
    set_item_map(&mut rt, nav_items());
    rt.surface.transcript_cursor = Some("a".into());
    rt.dispatch_action(UiAction::ToggleFold).await.unwrap();
    assert!(rt.surface.folds.is_empty());
}

fn set_scroll_ctx(rt: &mut TuiRuntime, total: u64, height: u64, items: serde_json::Value) {
    rt.surface.panel_state.insert(
        "transcript".to_string(),
        serde_json::json!({
            "total_rows": total,
            "viewport_height": height,
            "item_map": items,
        }),
    );
}

#[tokio::test]
async fn auto_scroll_reveals_item_above_window() {
    let (_dir, mut rt, _rx) = make_runtime().await;
    // 100 rows, 20-row viewport, offset 0 = pinned to bottom (window
    // [80,100)). Cursor on item "a" at rows [0,5) — above the window.
    let items = serde_json::json!([
        { "item_id": "a", "foldable": false, "start_row": 0, "end_row": 5 },
        { "item_id": "z", "foldable": false, "start_row": 95, "end_row": 100 },
    ]);
    set_scroll_ctx(&mut rt, 100, 20, items);
    rt.surface.scroll_offsets.insert("transcript".into(), 0);
    rt.surface.transcript_cursor = Some("a".into());

    rt.ensure_cursor_visible();
    // To place row 0 at the top: offset = total - visible - 0 = 80.
    assert_eq!(rt.surface.scroll_offsets.get("transcript"), Some(&80));
}

#[tokio::test]
async fn auto_scroll_aligns_top_for_item_taller_than_viewport() {
    let (_dir, mut rt, _rx) = make_runtime().await;
    let items = serde_json::json!([
        { "item_id": "big", "foldable": true, "fold_id": "big",
          "fold_type": "shell", "open": true, "start_row": 10, "end_row": 60 },
    ]);
    set_scroll_ctx(&mut rt, 100, 20, items);
    rt.surface.scroll_offsets.insert("transcript".into(), 0);
    rt.surface.transcript_cursor = Some("big".into());

    rt.ensure_cursor_visible();
    // Item is taller than the viewport, so align its top (row 10):
    // offset = 100 - 20 - 10 = 70.
    assert_eq!(rt.surface.scroll_offsets.get("transcript"), Some(&70));
}

#[tokio::test]
async fn auto_scroll_leaves_visible_item_untouched() {
    let (_dir, mut rt, _rx) = make_runtime().await;
    // Window with offset 0 shows rows [80,100); item "z" at [95,100) is
    // already fully visible, so the offset must not change.
    let items = serde_json::json!([
        { "item_id": "z", "foldable": false, "start_row": 95, "end_row": 100 },
    ]);
    set_scroll_ctx(&mut rt, 100, 20, items);
    rt.surface.scroll_offsets.insert("transcript".into(), 0);
    rt.surface.transcript_cursor = Some("z".into());

    rt.ensure_cursor_visible();
    assert_eq!(rt.surface.scroll_offsets.get("transcript"), Some(&0));
}

#[tokio::test]
async fn loading_retries_only_requested_cursor_visibility() {
    use ratatui::backend::TestBackend;

    // Each clock call exceeds the cooperative deadline: one message per frame.
    for action in ["commit", "next", "plain", "clear"] {
        let (_dir, mut rt, _rx) = make_runtime().await;
        rt.snapshot.transcript.messages = (0..12)
            .map(|i| {
                rb_ipc::TranscriptMessage::user_text(if i == 0 {
                    "unique loading needle".to_string()
                } else {
                    format!("later message {i}\nsecond line\nthird line")
                })
            })
            .collect();
        let first_id = rt.snapshot.transcript.messages[0].id.clone();
        rt.lua
            .eval_json(
                "rb.ui.history_slice_ms = nil; local t = 0; rb.ui.monotonic_ms = function() t = t + 25; return t end; return true",
            )
            .unwrap();
        let mut terminal = ratatui::Terminal::new(TestBackend::new(100, 20)).unwrap();
        terminal.draw(|frame| rt.draw(frame).unwrap()).unwrap();
        assert_eq!(rt.surface.panel_state["transcript"]["loading"], true);
        rt.surface.transcript_cursor = Some(first_id.clone());
        if action == "next" {
            rt.surface.search_query = Some("unique loading needle".into());
            rt.recompute_search_matches();
            rt.goto_search_match(1);
        } else if action != "plain" {
            rt.surface.mode = "search".into();
            rt.surface.search_input = "unique loading needle".into();
            rt.handle_search_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
                .await
                .unwrap();
        }
        if action != "plain" {
            assert_eq!(
                rt.surface.pending_cursor_visibility.as_ref(),
                Some(&first_id)
            );
        }
        if action == "clear" {
            rt.surface.transcript_cursor = None;
        }
        let mut draws = 0;
        while rt.pump_ui_effects().await.unwrap().changed {
            draws += 1;
            assert!(draws < 30, "persistent redraw for {action}");
            terminal.draw(|frame| rt.draw(frame).unwrap()).unwrap();
        }
        assert!(draws > 1);
        assert_ne!(rt.surface.panel_state["transcript"]["loading"], true);
        assert!(rt.surface.pending_cursor_visibility.is_none());
        let offset = rt
            .surface
            .scroll_offsets
            .get("transcript")
            .copied()
            .unwrap_or(0);
        if matches!(action, "commit" | "next") {
            assert!(offset > 0);
            let panel = &rt.surface.panel_state["transcript"];
            let total = panel["total_rows"].as_u64().unwrap();
            let height = panel["viewport_height"].as_u64().unwrap();
            let top = total - height.min(total) - u64::from(offset);
            let items = rt.transcript_item_map();
            let item = items
                .iter()
                .find(|item| item["item_id"] == first_id)
                .unwrap();
            assert!(item["start_row"].as_u64().unwrap() >= top);
            assert!(item["end_row"].as_u64().unwrap() <= top + height);
            let screen: String = terminal
                .backend()
                .buffer()
                .content
                .iter()
                .map(|cell| cell.symbol())
                .collect();
            assert!(screen.contains("unique loading needle"));
        } else {
            assert_eq!(offset, 0, "unsolicited scroll for {action}");
        }
        terminal.draw(|frame| rt.draw(frame).unwrap()).unwrap();
        assert!(!rt.pump_ui_effects().await.unwrap().changed);
    }
}

fn thinking_items() -> serde_json::Value {
    serde_json::json!([
        { "item_id": "m1:1", "foldable": true, "fold_id": "m1:1",
          "fold_type": "thinking", "open": false, "start_row": 0, "end_row": 1 },
        { "item_id": "t1", "foldable": true, "fold_id": "t1",
          "fold_type": "shell", "open": false, "start_row": 1, "end_row": 3 },
    ])
}

#[tokio::test]
async fn the_thinking_toggle_changes_neither_mode_nor_input_nor_turn() {
    let (_dir, mut rt, _rx) = make_runtime().await;
    simulate_turn_in_progress(&mut rt);
    set_item_map(&mut rt, thinking_items());
    rt.surface.mode = "insert".into();
    rt.surface.input.text = "half a reply".into();
    rt.surface.input.cursor = 4;
    rt.surface.scroll_offsets.insert("transcript".into(), 7);

    rt.dispatch_action(UiAction::ToggleThinking).await.unwrap();

    assert!(rt.surface.thinking_flipped);
    assert_eq!(rt.surface.scroll_offsets.get("transcript"), Some(&7));
    assert_eq!(rt.surface.mode, "insert");
    assert_eq!(rt.surface.focus, None);
    assert_eq!(rt.surface.input.text, "half a reply");
    assert_eq!(rt.surface.input.cursor, 4);
    assert!(rt.surface.waiting_since.is_some(), "the turn was cancelled");

    rt.dispatch_action(UiAction::ToggleThinking).await.unwrap();
    assert!(!rt.surface.thinking_flipped);
}

#[tokio::test]
async fn the_thinking_toggle_drops_block_folds_and_keeps_the_others() {
    let (_dir, mut rt, _rx) = make_runtime().await;
    set_item_map(&mut rt, thinking_items());
    rt.surface.folds.insert("m1:1".into(), true);
    rt.surface.folds.insert("t1".into(), true);

    rt.dispatch_action(UiAction::ToggleThinking).await.unwrap();

    assert!(!rt.surface.folds.contains_key("m1:1"));
    assert_eq!(rt.surface.folds.get("t1"), Some(&true));
}

#[tokio::test]
async fn entering_and_leaving_normal_mode_leave_the_thinking_flag_alone() {
    let (_dir, mut rt, _rx) = make_runtime().await;
    set_item_map(&mut rt, thinking_items());
    rt.surface.mode = "insert".into();
    rt.dispatch_action(UiAction::ToggleThinking).await.unwrap();

    // Esc in insert mode enters normal mode, Esc there returns.
    rt.dispatch_action(UiAction::InterruptForQueue)
        .await
        .unwrap();
    assert_eq!(rt.surface.mode, "normal");
    assert!(rt.surface.thinking_flipped);
    rt.dispatch_action(UiAction::InterruptForQueue)
        .await
        .unwrap();
    assert_eq!(rt.surface.mode, "insert");
    assert!(rt.surface.thinking_flipped);
    rt.dispatch_action(UiAction::EnterNormalMode).await.unwrap();
    rt.dispatch_action(UiAction::ReturnToInsert).await.unwrap();
    assert!(rt.surface.thinking_flipped);
}

#[tokio::test]
async fn the_thinking_toggle_keeps_normal_mode_navigation() {
    let (_dir, mut rt, _rx) = make_runtime().await;
    set_item_map(&mut rt, thinking_items());
    rt.dispatch_action(UiAction::EnterNormalMode).await.unwrap();
    let cursor = rt.surface.transcript_cursor.clone();

    rt.dispatch_action(UiAction::ToggleThinking).await.unwrap();

    assert_eq!(rt.surface.mode, "normal");
    assert_eq!(rt.surface.transcript_cursor, cursor);
}

#[tokio::test]
async fn set_all_folds_writes_every_fold_id() {
    let (_dir, mut rt, _rx) = make_runtime().await;
    set_item_map(&mut rt, nav_items());

    rt.dispatch_action(UiAction::SetAllFolds { open: false })
        .await
        .unwrap();
    assert_eq!(rt.surface.folds.get("b"), Some(&false));
    assert_eq!(rt.surface.folds.get("c"), Some(&false));
    // The non-foldable item "a" gets no entry.
    assert!(!rt.surface.folds.contains_key("a"));
}

// -----------------------------------------------------------------------
// Input sent during a turn: steering, the daemon's queue, deferred commands
// -----------------------------------------------------------------------

/// Helper: put the runtime into a "turn in progress" state.
pub(super) fn simulate_turn_in_progress(runtime: &mut TuiRuntime) {
    runtime.surface.waiting_since = Some(Instant::now());
    runtime.snapshot.transcript.streaming.waiting = true;
    runtime.snapshot.daemon.status = "streaming".to_string();
}

/// A runtime whose daemon logs every request it gets and stays up.
pub(super) async fn make_runtime_logging() -> (
    tempfile::TempDir,
    TuiRuntime,
    std::sync::Arc<std::sync::Mutex<Vec<ClientRequest>>>,
) {
    let (link, mut daemon) = memory_link(TEST_BUILD);
    let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = log.clone();
    tokio::spawn(async move {
        while let Some((_, request)) = daemon.next_request().await {
            seen.lock().unwrap().push(request);
        }
    });
    (
        tempfile::tempdir().unwrap(),
        make_runtime_with_client(link),
        log,
    )
}

/// The requests the daemon got so far, once the runtime's sends have landed.
pub(super) async fn sent(
    log: &std::sync::Arc<std::sync::Mutex<Vec<ClientRequest>>>,
) -> Vec<ClientRequest> {
    tokio::time::sleep(Duration::from_millis(30)).await;
    log.lock().unwrap().clone()
}

pub(super) fn queued(
    id: &str,
    seq: u64,
    delivery: rb_ipc::Delivery,
    text: &str,
) -> rb_ipc::QueuedInput {
    rb_ipc::QueuedInput {
        client_msg_id: id.into(),
        seq,
        delivery,
        text: text.into(),
        images: Vec::new(),
        from: "tui".into(),
    }
}

pub(super) fn submitted(request: &ClientRequest) -> (&str, rb_ipc::Delivery, &str) {
    match request {
        ClientRequest::SubmitInput {
            content,
            delivery,
            client_msg_id,
            ..
        } => (content.as_str(), *delivery, client_msg_id.as_str()),
        other => panic!("expected SubmitInput, got {other:?}"),
    }
}

#[tokio::test]
async fn enter_during_a_turn_steers_and_the_daemon_holds_the_message() {
    use rb_ipc::Delivery;
    let (_dir, mut runtime, log) = make_runtime_logging().await;
    runtime.surface.mode = "insert".into();
    simulate_turn_in_progress(&mut runtime);
    let status = runtime.snapshot.daemon.status.clone();

    runtime.surface.input.text = "use tabs".into();
    runtime.surface.input.cursor = 8;
    runtime
        .dispatch_action(UiAction::Input(InputAction::Submit))
        .await
        .expect("submit");

    let requests = sent(&log).await;
    assert_eq!(requests.len(), 1);
    let (content, delivery, id) = submitted(&requests[0]);
    assert_eq!((content, delivery), ("use tabs", Delivery::Steer));
    assert!(!id.is_empty());
    // The terminal keeps no copy: the daemon's list says what waits.
    assert!(runtime.surface.deferred_commands.is_empty());
    assert_eq!(runtime.surface.input.text, "");
    // The turn goes on as it was: nothing restarts its spinner.
    assert_eq!(runtime.snapshot.daemon.status, status);
}

#[tokio::test]
async fn a_modifier_queues_and_another_sends_now() {
    use rb_ipc::Delivery;
    let (_dir, mut runtime, log) = make_runtime_logging().await;
    runtime.surface.mode = "insert".into();
    simulate_turn_in_progress(&mut runtime);

    for (action, text) in [
        (InputAction::Queue, "after this"),
        (InputAction::SendNow, "now"),
    ] {
        runtime.surface.input.text = text.into();
        runtime.surface.input.cursor = text.len();
        runtime
            .dispatch_action(UiAction::Input(action))
            .await
            .expect("submit");
    }
    let requests = sent(&log).await;
    let sent: Vec<_> = requests.iter().map(submitted).collect();
    assert_eq!(sent[0].0, "after this");
    assert_eq!(sent[0].1, Delivery::Queue);
    assert_eq!(sent[1].0, "now");
    assert_eq!(sent[1].1, Delivery::Interrupt);
    assert_ne!(sent[0].2, sent[1].2, "each message has an id of its own");
    assert!(runtime.snapshot.daemon.status.contains("interrupting"));
}

#[tokio::test]
async fn a_message_sent_while_idle_starts_the_spinner_and_goes_the_same_way() {
    use rb_ipc::Delivery;
    let (_dir, mut runtime, log) = make_runtime_logging().await;
    runtime.surface.mode = "insert".into();
    assert!(!runtime.is_agent_running());

    runtime.surface.input.text = "hello".into();
    runtime.surface.input.cursor = 5;
    runtime
        .dispatch_action(UiAction::Input(InputAction::Submit))
        .await
        .expect("submit");

    let requests = sent(&log).await;
    let (content, delivery, _) = submitted(&requests[0]);
    assert_eq!((content, delivery), ("hello", Delivery::Steer));
    assert!(runtime.is_agent_running(), "the spinner is up at once");
}

#[tokio::test]
async fn the_daemons_queue_is_drawn_as_cards_with_their_delivery() {
    use rb_ipc::Delivery;
    let (_dir, mut runtime, _log) = make_runtime_logging().await;
    simulate_turn_in_progress(&mut runtime);
    runtime
        .handle_server_event(ServerEvent::InputQueue {
            session_id: "s-1".into(),
            items: vec![
                queued("a", 1, Delivery::Steer, "use tabs"),
                queued("b", 2, Delivery::Queue, "then run the tests"),
            ],
        })
        .await
        .unwrap();
    runtime.surface.deferred_commands.push("/compact".into());

    let mut terminal = ratatui::Terminal::new(TestBackend::new(100, 30)).unwrap();
    terminal
        .draw(|f| runtime.draw(f).expect("draw ok"))
        .unwrap();
    let cards: Vec<(String, String, bool)> = runtime
        .snapshot
        .queued_messages
        .iter()
        .map(|c| (c.text.clone(), c.delivery.clone(), c.command))
        .collect();
    assert_eq!(
        cards,
        [
            ("use tabs".into(), "steer".into(), false),
            ("then run the tests".into(), "queue".into(), false),
            ("/compact".into(), String::new(), true),
        ]
    );
    let screen = screen_text(&terminal);
    assert!(screen.contains("steering"), "{screen}");
    assert!(screen.contains("use tabs"), "{screen}");
    assert!(
        screen.contains("queued, sent when the turn ends"),
        "{screen}"
    );
    assert!(screen.contains("queued command"), "{screen}");
}

fn screen_text(terminal: &ratatui::Terminal<TestBackend>) -> String {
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

#[tokio::test]
async fn escape_during_a_turn_interrupts_for_oldest_without_pulling_back() {
    use rb_ipc::Delivery;
    let (_dir, mut runtime, log) = make_runtime_logging().await;
    runtime.surface.mode = "insert".into();
    simulate_turn_in_progress(&mut runtime);
    runtime
        .handle_server_event(ServerEvent::InputQueue {
            session_id: "s-1".into(),
            items: vec![
                queued("a", 1, Delivery::Steer, "first"),
                queued("b", 2, Delivery::Queue, "second"),
            ],
        })
        .await
        .unwrap();

    let esc = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
    runtime.handle_key(esc).await.unwrap();
    runtime.handle_key(esc).await.unwrap();
    let requests = sent(&log).await;
    let [
        ClientRequest::InterruptForQueue {
            session_id,
            transition_id: Some(first),
        },
        ClientRequest::InterruptForQueue {
            transition_id: Some(repeat),
            ..
        },
    ] = requests.as_slice()
    else {
        panic!("expected two typed interrupts: {requests:?}");
    };
    assert_eq!(session_id, "s-1");
    assert_eq!(
        first, repeat,
        "repeated Esc in one handoff shares its identity"
    );
    runtime
        .handle_server_event(ServerEvent::InputDelivered {
            session_id: "s-1".into(),
            client_msg_id: "a".into(),
            seq: 1,
            delivery: Delivery::Steer,
            starts_turn: true,
        })
        .await
        .unwrap();
    runtime.handle_key(esc).await.unwrap();
    let requests = sent(&log).await;
    let ClientRequest::InterruptForQueue {
        transition_id: Some(later),
        ..
    } = &requests[2]
    else {
        panic!("expected a new interrupt");
    };
    assert_ne!(first, later, "Esc on the new turn remains valid");
    assert!(runtime.surface.input.text.is_empty());
    assert!(runtime.surface.pulling_back.is_empty());
}

#[tokio::test]
async fn pulled_back_escape_handoff_does_not_suppress_cancel_of_a_legacy_turn() {
    use rb_ipc::Delivery;
    let (_dir, mut runtime, log) = make_runtime_logging().await;
    runtime.surface.mode = "insert".into();
    simulate_turn_in_progress(&mut runtime);
    runtime
        .handle_server_event(ServerEvent::InputQueue {
            session_id: "s-1".into(),
            items: vec![queued("q", 1, Delivery::Queue, "pending")],
        })
        .await
        .unwrap();
    let esc = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
    runtime.handle_key(esc).await.unwrap();
    let ClientRequest::InterruptForQueue {
        transition_id: Some(first),
        ..
    } = &sent(&log).await[0]
    else {
        panic!("expected interrupt");
    };
    let first = first.clone();

    // The selected message is pulled back before the cancelled turn frees its
    // slot: no InputDelivered will announce the handoff.
    runtime
        .handle_server_event(ServerEvent::InputRemoved {
            session_id: "s-1".into(),
            item: queued("q", 1, Delivery::Queue, "pending"),
        })
        .await
        .unwrap();
    runtime
        .handle_server_event(ServerEvent::InputQueue {
            session_id: "s-1".into(),
            items: vec![],
        })
        .await
        .unwrap();
    runtime.handle_key(esc).await.unwrap();
    let requests = sent(&log).await;
    let ClientRequest::InterruptForQueue {
        transition_id: Some(repeat),
        ..
    } = &requests[1]
    else {
        panic!("expected a repeated interrupt");
    };
    assert_eq!(
        first, *repeat,
        "a retry before TurnReady belongs to the old turn"
    );
    runtime
        .handle_server_event(ServerEvent::TurnReady {
            session_id: "s-1".into(),
        })
        .await
        .unwrap();
    // A legacy SendMessage produces no InputDelivered, but does start a turn.
    simulate_turn_in_progress(&mut runtime);
    runtime.handle_key(esc).await.unwrap();
    let ClientRequest::InterruptForQueue {
        transition_id: Some(next),
        ..
    } = &sent(&log).await[2]
    else {
        panic!("expected interrupt for the legacy turn");
    };
    assert_ne!(first, *next);
}

#[tokio::test]
async fn an_unfulfilled_handoff_ends_when_its_queue_drains_or_another_turn_starts() {
    use rb_ipc::Delivery;
    let (_dir, mut runtime, log) = make_runtime_logging().await;
    runtime.surface.mode = "insert".into();
    simulate_turn_in_progress(&mut runtime);
    runtime
        .handle_server_event(ServerEvent::InputQueue {
            session_id: "s-1".into(),
            items: vec![queued("q", 1, Delivery::Queue, "pending")],
        })
        .await
        .unwrap();
    runtime.interrupt_for_queue().await.unwrap();
    runtime
        .handle_server_event(ServerEvent::TurnReady {
            session_id: "s-1".into(),
        })
        .await
        .unwrap();
    runtime.interrupt_for_queue().await.unwrap();
    let requests = sent(&log).await;
    let (Some(first), Some(repeat)) = (
        match &requests[0] {
            ClientRequest::InterruptForQueue { transition_id, .. } => transition_id,
            _ => panic!("expected interrupt"),
        },
        match &requests[1] {
            ClientRequest::InterruptForQueue { transition_id, .. } => transition_id,
            _ => panic!("expected interrupt"),
        },
    ) else {
        panic!("missing transition id");
    };
    assert_eq!(first, repeat, "TurnReady precedes the queued handoff");
    let first = first.clone();
    runtime
        .handle_server_event(ServerEvent::InputQueue {
            session_id: "s-1".into(),
            items: vec![],
        })
        .await
        .unwrap();
    runtime.interrupt_for_queue().await.unwrap();
    let requests = sent(&log).await;
    let ClientRequest::InterruptForQueue {
        transition_id: Some(next),
        ..
    } = &requests[2]
    else {
        panic!("expected a fresh transition");
    };
    assert_ne!(first, *next);
    // A command can start a turn without delivering queued input either.
    runtime
        .handle_server_event(ServerEvent::TurnReady {
            session_id: "s-1".into(),
        })
        .await
        .unwrap();
    runtime
        .handle_server_event(ServerEvent::AssistantMessageStart)
        .await
        .unwrap();
    runtime.interrupt_for_queue().await.unwrap();
    let requests = sent(&log).await;
    let ClientRequest::InterruptForQueue {
        transition_id: Some(command_id),
        ..
    } = &requests[3]
    else {
        panic!("expected command turn interrupt");
    };
    assert_ne!(next, command_id);
}

#[tokio::test]
async fn lua_can_override_escape_while_running_and_search_keeps_its_escape() {
    let (_dir, mut runtime, mut rx) = make_runtime().await;
    let cfg_dir = tempfile::tempdir().unwrap();
    let cfg = cfg_dir.path().join("test.lua");
    std::fs::write(&cfg, "rb.ui.keymap.set('insert', '<Esc>', 'noop')\n").unwrap();
    runtime.lua.run_test_file(&cfg).unwrap();
    runtime.surface.mode = "insert".into();
    simulate_turn_in_progress(&mut runtime);
    runtime
        .handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
        .await
        .unwrap();
    assert!(
        rx.try_recv().is_err(),
        "Lua binding must win over the default"
    );
    runtime.surface.mode = "search".into();
    runtime
        .handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
        .await
        .unwrap();
    assert!(
        rx.try_recv().is_err(),
        "search consumes Escape before the keymap"
    );
}

#[tokio::test]
async fn escape_with_nothing_waiting_still_cancels_the_turn() {
    let (_dir, mut runtime, rx) = make_runtime().await;
    runtime.surface.mode = "insert".into();
    simulate_turn_in_progress(&mut runtime);

    runtime
        .handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
        .await
        .unwrap();

    match rx.await.expect("a request") {
        ClientRequest::InterruptForQueue { session_id, .. } => assert_eq!(session_id, "s-1"),
        other => panic!("expected InterruptForQueue, got {other:?}"),
    }
}

#[tokio::test]
async fn escape_does_not_pull_a_deferred_command_back() {
    use rb_ipc::Delivery;
    let (_dir, mut runtime, log) = make_runtime_logging().await;
    runtime.surface.mode = "insert".into();
    simulate_turn_in_progress(&mut runtime);
    runtime
        .handle_server_event(ServerEvent::InputQueue {
            session_id: "s-1".into(),
            items: vec![queued("a", 1, Delivery::Queue, "message")],
        })
        .await
        .unwrap();
    runtime.surface.deferred_commands.push("/compact".into());

    runtime
        .handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
        .await
        .unwrap();
    assert!(runtime.surface.input.text.is_empty());
    assert_eq!(runtime.surface.deferred_commands, ["/compact"]);
    assert!(matches!(
        sent(&log).await.as_slice(),
        [ClientRequest::InterruptForQueue { .. }]
    ));
}

#[tokio::test]
async fn a_message_removed_for_the_input_box_is_not_queued_again() {
    use rb_ipc::Delivery;
    let (_dir, mut runtime, _log) = make_runtime_logging().await;
    runtime
        .handle_server_event(ServerEvent::InputQueue {
            session_id: "s-1".into(),
            items: vec![queued("a", 1, Delivery::Queue, "first")],
        })
        .await
        .unwrap();
    runtime
        .handle_server_event(ServerEvent::InputDelivered {
            session_id: "s-1".into(),
            client_msg_id: "a".into(),
            seq: 1,
            delivery: Delivery::Queue,
            starts_turn: false,
        })
        .await
        .unwrap();
    assert!(
        runtime.snapshot.queue.is_empty(),
        "a delivered message no longer waits"
    );
}

#[tokio::test]
async fn a_turn_the_daemon_starts_for_a_waiting_message_arms_the_spinner() {
    use rb_ipc::Delivery;
    let (_dir, mut runtime, _log) = make_runtime_logging().await;
    assert!(!runtime.is_agent_running());
    runtime
        .handle_server_event(ServerEvent::InputDelivered {
            session_id: "s-1".into(),
            client_msg_id: "a".into(),
            seq: 1,
            delivery: Delivery::Queue,
            starts_turn: true,
        })
        .await
        .unwrap();
    assert!(
        runtime.is_agent_running(),
        "Esc and Ctrl-C reach the turn the daemon began"
    );
}

#[tokio::test]
async fn up_arrow_takes_the_newest_waiting_message_back() {
    use rb_ipc::Delivery;
    let (_dir, mut runtime, log) = make_runtime_logging().await;
    runtime.surface.mode = "insert".into();
    runtime
        .handle_server_event(ServerEvent::InputQueue {
            session_id: "s-1".into(),
            items: vec![
                queued("a", 1, Delivery::Queue, "first"),
                queued("b", 2, Delivery::Queue, "second"),
            ],
        })
        .await
        .unwrap();
    assert!(runtime.surface.input.text.is_empty());

    runtime
        .dispatch_action(UiAction::Input(InputAction::MoveUp))
        .await
        .unwrap();

    let requests = sent(&log).await;
    assert!(matches!(
        &requests[0],
        ClientRequest::RemoveQueued { client_msg_id, .. } if client_msg_id == "b"
    ));
    runtime
        .handle_server_event(ServerEvent::InputRemoved {
            session_id: "s-1".into(),
            item: queued("b", 2, Delivery::Queue, "second"),
        })
        .await
        .unwrap();
    assert_eq!(runtime.surface.input.text, "second");
}

#[tokio::test]
async fn up_arrow_on_empty_with_nothing_waiting_goes_to_history() {
    let (_dir, mut runtime, log) = make_runtime_logging().await;
    runtime.surface.mode = "insert".into();
    runtime.surface.input.history.push("old message".into());

    runtime
        .dispatch_action(UiAction::Input(InputAction::MoveUp))
        .await
        .unwrap();

    assert_eq!(runtime.surface.input.text, "old message");
    assert!(sent(&log).await.is_empty());
}

#[tokio::test]
async fn turn_ready_with_nothing_deferred_sends_nothing() {
    let (_dir, mut runtime, log) = make_runtime_logging().await;

    runtime
        .handle_server_event(ServerEvent::TurnReady {
            session_id: "s-1".into(),
        })
        .await
        .unwrap();

    assert!(runtime.surface.deferred_commands.is_empty());
    assert!(sent(&log).await.is_empty());
}

#[tokio::test]
async fn cancel_keeps_what_waits() {
    use rb_ipc::Delivery;
    let (_dir, mut runtime, rx) = make_runtime().await;
    simulate_turn_in_progress(&mut runtime);
    runtime
        .handle_server_event(ServerEvent::InputQueue {
            session_id: "s-1".into(),
            items: vec![queued("a", 1, Delivery::Queue, "should survive cancel")],
        })
        .await
        .unwrap();
    runtime.surface.deferred_commands.push("/compact".into());

    let control = runtime.handle_cancel_or_exit().await.unwrap();
    assert!(matches!(control, LoopControl::Continue));

    // The daemon starts the queued message once the turn has ended, and the
    // command waits for that.
    assert_eq!(runtime.snapshot.queue.len(), 1);
    assert_eq!(runtime.surface.deferred_commands, ["/compact"]);
    match rx.await.expect("cancel request") {
        ClientRequest::CancelTurn { session_id } => assert_eq!(session_id, "s-1"),
        other => panic!("expected CancelTurn, got {other:?}"),
    }
}

/// Type `text` into the input box and press Enter.
async fn submit_text(runtime: &mut TuiRuntime, text: &str) -> LoopControl {
    runtime.surface.mode = "insert".into();
    runtime.surface.input.text = text.into();
    runtime.surface.input.cursor = text.len();
    runtime
        .dispatch_action(UiAction::Input(InputAction::Submit))
        .await
        .expect("submit")
}

#[tokio::test]
async fn a_local_overlay_command_runs_at_once_during_a_turn() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    simulate_turn_in_progress(&mut runtime);

    submit_text(&mut runtime, "/jobs").await;

    // Deferred, the overlay would open when the turn ends and take the keys
    // typed meanwhile.
    assert!(runtime.surface.deferred_commands.is_empty());
    runtime.pump_ui_effects().await.unwrap();
    assert_eq!(
        runtime.lua_ui.windows.wins.len(),
        1,
        "the jobs window is open"
    );

    // Typing goes to the window, not to a later one.
    runtime.surface.modal_stack.clear();
    submit_text(&mut runtime, "/help").await;
    assert!(runtime.surface.deferred_commands.is_empty());
}

#[tokio::test]
async fn a_command_that_needs_the_turn_is_deferred_and_says_so() {
    let (_dir, mut runtime, mut rx) = make_runtime().await;
    register_compact(&mut runtime).await;
    simulate_turn_in_progress(&mut runtime);

    submit_text(&mut runtime, "/compact keep the API notes").await;

    assert_eq!(
        runtime.surface.deferred_commands,
        ["/compact keep the API notes"]
    );
    let status = &runtime.snapshot.daemon.status;
    assert!(
        status.starts_with("/compact queued") && status.contains("turn finishes"),
        "{status}"
    );
    assert!(
        rx.try_recv().is_err(),
        "nothing is sent to the daemon while it waits"
    );
    // The card in the transcript names it a command.
    let card = crate::state::QueuedMessageView::preview(&runtime.surface.deferred_commands[0], 0);
    assert!(card.command);
    assert!(!crate::state::QueuedMessageView::preview("hello", 0).command);
}

#[tokio::test]
async fn a_deferred_command_runs_when_the_turn_ends() {
    let (_dir, mut runtime, rx) = make_runtime().await;
    register_compact(&mut runtime).await;
    simulate_turn_in_progress(&mut runtime);
    submit_text(&mut runtime, "/compact").await;
    assert_eq!(runtime.surface.deferred_commands.len(), 1);

    runtime
        .handle_server_event(ServerEvent::TurnReady {
            session_id: "s-1".into(),
        })
        .await
        .unwrap();

    assert!(runtime.surface.deferred_commands.is_empty());
    let request = tokio::time::timeout(Duration::from_millis(100), rx)
        .await
        .expect("the deferred command runs")
        .expect("request capture");
    assert!(is_compact(&request), "{request:?}");
}

#[tokio::test]
async fn a_deferred_command_waits_while_the_daemon_has_messages_to_run() {
    use rb_ipc::Delivery;
    let (_dir, mut runtime, log) = make_runtime_logging().await;
    register_compact(&mut runtime).await;
    simulate_turn_in_progress(&mut runtime);
    runtime
        .handle_server_event(ServerEvent::InputQueue {
            session_id: "s-1".into(),
            items: vec![queued("a", 1, Delivery::Queue, "next")],
        })
        .await
        .unwrap();
    submit_text(&mut runtime, "/compact").await;

    // The daemon starts "next" right after this: `/compact` would meet it.
    runtime
        .handle_server_event(ServerEvent::TurnReady {
            session_id: "s-1".into(),
        })
        .await
        .unwrap();
    assert_eq!(runtime.surface.deferred_commands, ["/compact"]);
    assert!(sent(&log).await.is_empty());

    // The turn it starts ends with nothing left behind it.
    runtime
        .handle_server_event(ServerEvent::InputDelivered {
            session_id: "s-1".into(),
            client_msg_id: "a".into(),
            seq: 1,
            delivery: Delivery::Queue,
            starts_turn: true,
        })
        .await
        .unwrap();
    runtime
        .handle_server_event(ServerEvent::TurnReady {
            session_id: "s-1".into(),
        })
        .await
        .unwrap();
    assert!(runtime.surface.deferred_commands.is_empty());
    let requests = sent(&log).await;
    assert!(
        matches!(requests.as_slice(), [request] if is_compact(request)),
        "{requests:?}"
    );
}

#[tokio::test]
async fn a_model_picker_and_a_model_change_both_run_during_a_turn() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    simulate_turn_in_progress(&mut runtime);

    // The daemon applies a switch from the next turn on, so naming a model
    // does not wait for the turn, and bare `/model` is the picker.
    submit_text(&mut runtime, "/model some-model").await;
    assert!(runtime.surface.deferred_commands.is_empty());

    submit_text(&mut runtime, "/model").await;
    assert!(runtime.surface.deferred_commands.is_empty());
}

#[tokio::test]
async fn an_unknown_command_is_answered_during_a_turn() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    simulate_turn_in_progress(&mut runtime);

    submit_text(&mut runtime, "/nonsense").await;

    // The refusal is local, so there is nothing to wait for.
    assert!(runtime.surface.deferred_commands.is_empty());
}

#[tokio::test]
async fn quit_and_exit_leave_the_tui_idle_or_mid_turn() {
    for command in ["/quit", "/exit"] {
        let (_dir, mut runtime, _rx) = make_runtime().await;
        assert_eq!(submit_text(&mut runtime, command).await, LoopControl::Exit);

        // A turn in flight does not keep the user in: the daemon owns it.
        let (_dir, mut runtime, _rx) = make_runtime().await;
        simulate_turn_in_progress(&mut runtime);
        assert_eq!(submit_text(&mut runtime, command).await, LoopControl::Exit);
        assert!(runtime.surface.deferred_commands.is_empty());
    }
}

#[tokio::test]
async fn turn_cancelled_then_turn_ready_with_nothing_deferred() {
    let (_dir, mut runtime, mut rx) = make_runtime().await;
    simulate_turn_in_progress(&mut runtime);

    runtime
        .handle_server_event(ServerEvent::TurnCancelled {
            session_id: "s-1".into(),
        })
        .await
        .unwrap();
    runtime
        .handle_server_event(ServerEvent::TurnReady {
            session_id: "s-1".into(),
        })
        .await
        .unwrap();

    assert!(runtime.surface.deferred_commands.is_empty());
    assert!(rx.try_recv().is_err(), "nothing deferred → nothing sent");
}

// -----------------------------------------------------------------------
// Transcript search
// -----------------------------------------------------------------------

#[path = "reverse_search_tests.rs"]
mod reverse_search_tests;

#[tokio::test]
async fn enter_search_mode_transitions_from_insert_with_empty_input() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.surface.mode = "insert".into();
    runtime.surface.input.text.clear();

    runtime
        .dispatch_action(UiAction::EnterSearchMode)
        .await
        .unwrap();
    assert_eq!(runtime.surface.mode, "search");
    assert!(runtime.surface.search_input.is_empty());
    assert!(runtime.surface.search_query.is_none());
}

#[tokio::test]
async fn enter_search_mode_works_with_nonempty_input() {
    // `<C-f>` is a dedicated chord, so search enters regardless of input
    // contents — there is no conflict with slash commands. The main input
    // box is left untouched (search is a separate mode).
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.surface.mode = "insert".into();
    runtime.surface.input.text = "/help".into();

    runtime
        .dispatch_action(UiAction::EnterSearchMode)
        .await
        .unwrap();
    assert_eq!(runtime.surface.mode, "search");
    assert_eq!(runtime.surface.input.text, "/help");
}

#[tokio::test]
async fn slash_types_into_input_does_not_enter_search() {
    // Regression: a bare `/` must type into the input so slash commands
    // (`/help`, `/model`, ...) keep working. Transcript search lives on
    // `<C-f>`, never on `/`.
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.surface.mode = "insert".into();
    runtime.surface.input.text.clear();

    runtime
        .handle_key(KeyEvent::new(KeyCode::Char('/'), KeyModifiers::empty()))
        .await
        .unwrap();
    assert_eq!(runtime.surface.input.text, "/");
    assert_eq!(
        runtime.surface.mode, "insert",
        "`/` must not enter search mode"
    );
}

#[tokio::test]
async fn recompute_and_navigate_search_matches() {
    use rb_ipc::TranscriptMessage;
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.snapshot.transcript.messages = vec![
        TranscriptMessage::assistant_text("alpha beta gamma"),
        TranscriptMessage::assistant_text("nothing here"),
        TranscriptMessage::assistant_text("beta again"),
    ];

    runtime.surface.search_query = Some("beta".into());
    runtime.recompute_search_matches();

    assert_eq!(runtime.surface.search_matches, vec![0, 2]);
    assert_eq!(runtime.surface.current_match_idx, Some(0));

    // Forward wraps from the last match back to the first.
    runtime.goto_search_match(1);
    assert_eq!(runtime.surface.current_match_idx, Some(1));
    runtime.goto_search_match(1);
    assert_eq!(runtime.surface.current_match_idx, Some(0));

    // Backward wraps from the first match to the last.
    runtime.goto_search_match(-1);
    assert_eq!(runtime.surface.current_match_idx, Some(1));

    // The cursor follows the current match's message id. After the wrap
    // above, the current match is search_matches[1] = message index 2.
    let expected_id = runtime.snapshot.transcript.messages[2].id.clone();
    let cur_msg = runtime
        .surface
        .current_match_idx
        .and_then(|i| runtime.surface.search_matches.get(i).copied())
        .and_then(|i| {
            runtime
                .snapshot
                .transcript
                .messages
                .get(i)
                .map(|m| m.id.clone())
        });
    assert_eq!(cur_msg.as_deref(), Some(expected_id.as_str()));
    assert_eq!(
        runtime.surface.transcript_cursor.as_deref(),
        Some(expected_id.as_str())
    );
}

#[tokio::test]
async fn search_next_prev_noop_without_query() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.surface.search_query = None;
    runtime.surface.search_matches = vec![0, 1];
    runtime.surface.current_match_idx = None;
    // No committed query → navigation is a no-op.
    runtime.goto_search_match(1);
    assert!(runtime.surface.current_match_idx.is_none());
}

#[tokio::test]
async fn draw_renders_transcript_with_active_search_query() {
    // Exercises the Lua highlight path end to end: a committed query must
    // flow through ctx.search into the transcript renderer without raising
    // a Lua error, and the renderer must still publish panel state.
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.surface.mode = "normal".into();
    runtime.snapshot.transcript.messages = vec![
        rb_ipc::TranscriptMessage::assistant_text("find the needle in this haystack"),
        rb_ipc::TranscriptMessage::assistant_text("no match here"),
    ];
    runtime.surface.search_query = Some("needle".into());
    runtime.recompute_search_matches();
    assert_eq!(runtime.surface.search_matches, vec![0]);

    let mut terminal = ratatui::Terminal::new(TestBackend::new(40, 8)).unwrap();
    terminal
        .draw(|frame| runtime.draw(frame).expect("draw ok"))
        .expect("terminal draw ok");

    // The transcript panel should still report its state after rendering.
    assert!(runtime.surface.panel_state.contains_key("transcript"));
}

#[tokio::test]
async fn layout_frame_keeps_input_and_approval_within_visible_bounds() {
    for (width, height) in [(100, 40), (32, 14), (18, 6)] {
        let (_dir, mut runtime, _rx) = make_runtime().await;
        // Keep the sidebar out of this narrow-screen transcript/approval geometry probe.
        runtime.surface.hidden_panels.insert("agents".into());
        runtime.surface.input.text = "界🙂abc".into();
        runtime.surface.input.cursor = runtime.surface.input.text.len();
        runtime.snapshot.transcript.messages = (0..40)
            .map(|i| rb_ipc::TranscriptMessage::assistant_text(format!("history-{i:02}")))
            .collect();
        let mut terminal = ratatui::Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| runtime.draw(frame).unwrap()).unwrap();
        let input = runtime.lua.panel_state("input").unwrap();
        let cursor_x = input["cursor_x"].as_u64().unwrap() as u16;
        if width >= 10 && height >= 9 {
            assert_eq!(cursor_x, 10, "wide Unicode cursor has visual padding");
            assert_eq!(runtime.surface.input.text, "界🙂abc");
        }

        runtime.surface.mode = "approval".into();
        runtime
            .snapshot
            .approval
            .batch
            .push(crate::state::ApprovalRequestView {
                approval_id: "a1".into(),
                tool_name: "shell".into(),
                args: serde_json::json!({ "cmd": "line\n".repeat(80) }),
                ..Default::default()
            });
        terminal.draw(|frame| runtime.draw(frame).unwrap()).unwrap();
        let screen: Vec<String> = (0..height)
            .map(|y| {
                (0..width)
                    .map(|x| terminal.backend().buffer()[(x, y)].symbol().to_string())
                    .collect()
            })
            .collect();
        // The native card takes the input panel's rect while it shows.
        assert!(screen.iter().any(|row| row.contains("run shell")) || width < 22);
        assert!(
            !screen[height as usize - 1].contains("line"),
            "body must not bleed past card: {screen:?}"
        );
        // The drawn geometry is the card's own: the input panel's grown rect.
        let card = runtime.render_cache.areas["input"];
        let input_top = card.y;
        let transcript = runtime.lua.panel_state("transcript").unwrap();
        assert_eq!(
            transcript["viewport_height"].as_u64().unwrap(),
            input_top.max(1) as u64,
            "transcript viewport must end at approval card, not behind it ({width}x{height})"
        );
        assert!(
            input_top == 0 || screen[input_top as usize].contains('╭') || width < 22,
            "approval starts at bounded row: {screen:?}"
        );
        if input_top > 2 {
            assert!(
                screen[..input_top as usize]
                    .iter()
                    .any(|row| row.contains("history-39")),
                "live tail must remain readable above input: {screen:?}"
            );
            runtime
                .surface
                .scroll_offsets
                .insert("transcript".into(), 20);
            terminal.draw(|frame| runtime.draw(frame).unwrap()).unwrap();
            let older: Vec<String> = (0..input_top)
                .map(|y| {
                    (0..width)
                        .map(|x| terminal.backend().buffer()[(x, y)].symbol().to_string())
                        .collect()
                })
                .collect();
            assert!(
                !older.iter().any(|row| row.contains("history-39")),
                "scrolling shows older transcript, not rows behind input: {older:?}"
            );
        }
        runtime.surface.scroll_offsets.insert("input".into(), 50);
        terminal.draw(|frame| runtime.draw(frame).unwrap()).unwrap();
        let scrolled_screen: Vec<String> = (0..height)
            .map(|y| {
                (0..width)
                    .map(|x| terminal.backend().buffer()[(x, y)].symbol().to_string())
                    .collect()
            })
            .collect();
        // A scroll deeper than the rows is clamped: the card keeps its hint
        // and never paints past its rect.
        if width >= 31 {
            assert!(
                scrolled_screen.iter().any(|row| row.contains("more rows")),
                "scrolled card keeps its hidden-rows hint: {scrolled_screen:?}"
            );
        }
    }
}

#[tokio::test]
async fn narrow_input_cursor_never_occupies_a_border() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    for width in 0..=4 {
        for text in ["", "a"] {
            runtime.surface.input.text = text.into();
            runtime.surface.input.cursor = text.len();
            let mut terminal = ratatui::Terminal::new(TestBackend::new(width, 6)).unwrap();
            terminal.draw(|frame| runtime.draw(frame).unwrap()).unwrap();
            let state = runtime.lua.panel_state("input");
            if let Some(x) = state.as_ref().and_then(|s| s["cursor_x"].as_u64()) {
                assert!(
                    width >= 3 && x > 0 && x < u64::from(width - 1),
                    "width={width}, text={text:?}: {state:?}"
                );
            }
            if width >= 3 && text.is_empty() {
                assert!(
                    state
                        .as_ref()
                        .and_then(|s| s["cursor_x"].as_u64())
                        .is_some()
                );
            }
        }
    }
}

#[tokio::test]
async fn approval_does_not_shrink_a_side_by_side_transcript() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    let cfg_dir = tempfile::tempdir().unwrap();
    let cfg = cfg_dir.path().join("test.lua");
    std::fs::write(
        &cfg,
        r#"
        rb.ui.layout.register("split", {
          root = { direction = "horizontal", children = {
            { panel = "transcript", grow = 1 },
            { panel = "input", grow = 1 },
          } },
        })
    "#,
    )
    .unwrap();
    runtime.lua.run_test_file(&cfg).unwrap();
    runtime
        .lua
        .registries
        .layouts
        .lock()
        .unwrap()
        .activate("split")
        .unwrap();
    runtime.surface.mode = "approval".into();
    runtime
        .snapshot
        .approval
        .batch
        .push(crate::state::ApprovalRequestView {
            approval_id: "a1".into(),
            tool_name: "shell".into(),
            args: serde_json::json!({ "cmd": "echo review" }),
            ..Default::default()
        });
    runtime.snapshot.transcript.messages = vec![rb_ipc::TranscriptMessage::assistant_text(
        "side-by-side history",
    )];
    let mut terminal = ratatui::Terminal::new(TestBackend::new(80, 14)).unwrap();
    terminal.draw(|frame| runtime.draw(frame).unwrap()).unwrap();
    let base = runtime
        .lua
        .registries
        .layouts
        .lock()
        .unwrap()
        .solve("split", Rect::new(0, 0, 80, 14))
        .unwrap();
    let transcript = runtime.lua.panel_state("transcript").unwrap();
    assert_eq!(
        transcript["viewport_height"],
        base["transcript"].height.max(1)
    );
    let screen: String = terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect();
    assert!(screen.contains("side-by-side history"), "{screen}");
    assert!(screen.contains("echo review"), "{screen}");
}

#[tokio::test]
async fn a_tiny_terminal_shows_the_call_without_inviting_blind_approval() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.surface.mode = "approval".into();
    runtime
        .snapshot
        .approval
        .batch
        .push(crate::state::ApprovalRequestView {
            approval_id: "a1".into(),
            tool_name: "shell".into(),
            args: serde_json::json!({ "command": "echo review\necho another" }),
            ..Default::default()
        });
    let mut terminal = ratatui::Terminal::new(TestBackend::new(80, 5)).unwrap();
    terminal.draw(|frame| runtime.draw(frame).unwrap()).unwrap();
    let screen: String = terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect();
    assert!(
        screen.contains("run shell"),
        "the title names the call: {screen}"
    );
    assert!(screen.contains("echo review"), "{screen}");
    assert!(
        runtime.surface.approval_reviewable.is_none(),
        "a card that cannot show its body must not take a positive answer"
    );
    // `d` unfolds the whole body once the screen has room for it.
    runtime.surface.approval_expanded = true;
    terminal.resize(Rect::new(0, 0, 80, 14)).unwrap();
    terminal.draw(|frame| runtime.draw(frame).unwrap()).unwrap();
    let expanded: String = terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect();
    assert!(expanded.contains("echo another"), "{expanded}");
}

// The card must scale with the request: a long multi-line command earns
// more rows than the floor, and no request may push the card past half the
// screen.
#[tokio::test]
async fn approval_card_height_scales_with_command() {
    let (client, _daemon) = test_client_disconnected().await;
    let mut runtime = make_runtime_with_client(client);
    let area = ratatui::layout::Rect::new(0, 0, 100, 40);

    let mut req = crate::state::ApprovalRequestView {
        approval_id: "a1".into(),
        tool_name: "shell".into(),
        args: serde_json::json!({ "command": "ls" }),
        ..Default::default()
    };
    runtime.snapshot.approval.batch.push(req.clone());
    let small = runtime.approval_card_height(area, area.width);
    assert!(small >= 8, "floor of 8 rows: {small}");

    req.args = serde_json::json!({ "command": "cargo build\ncargo test\ncargo clippy\ncargo fmt\ncargo doc\ncargo bench\ncargo run\ncargo check" });
    runtime.snapshot.approval.batch[0] = req.clone();
    let tall = runtime.approval_card_height(area, area.width);
    assert!(
        tall > small,
        "multi-line command needs more rows: {tall} vs {small}"
    );

    req.args = serde_json::json!({ "command": "x\n".repeat(200) });
    runtime.snapshot.approval.batch[0] = req;
    let capped = runtime.approval_card_height(area, area.width);
    assert!(
        capped >= tall,
        "bigger command never shrinks the card: {capped}"
    );
    assert!(
        capped <= area.height / 2,
        "card never exceeds half the screen: {capped}"
    );
}

// `d` toggles the unfolded body; answering the card resets it so the next
// batch starts folded.
#[tokio::test]
async fn approval_toggle_details_expands_and_resets() {
    let (client, _daemon) = test_client_disconnected().await;
    let mut runtime = make_runtime_with_client(client);
    runtime.surface.mode = "approval".into();
    runtime
        .snapshot
        .approval
        .batch
        .push(crate::state::ApprovalRequestView {
            approval_id: "a1".into(),
            tool_name: "shell".into(),
            args: serde_json::json!({ "command": "ls" }),
            ..Default::default()
        });

    runtime
        .dispatch_action(UiAction::ApprovalToggleDetails)
        .await
        .expect("toggle ok");
    assert!(runtime.surface.approval_expanded, "d must unfold");

    let area = ratatui::layout::Rect::new(0, 0, 100, 40);
    // The unfolded card wants (nearly) the whole screen.
    let wanted = if runtime.surface.approval_expanded {
        area.height.saturating_sub(1)
    } else {
        runtime.approval_card_height(area, area.width)
    };
    assert!(wanted > runtime.approval_card_height(area, area.width));

    runtime
        .dispatch_action(UiAction::ApprovalToggleDetails)
        .await
        .expect("toggle ok");
    assert!(!runtime.surface.approval_expanded, "second d folds");

    // A new approval batch always starts folded.
    runtime.surface.approval_expanded = true;
    runtime.surface.mode = "insert".into();
    runtime
        .handle_server_event(ServerEvent::BatchApprovalRequested {
            session_id: "s-1".into(),
            items: vec![shell_item("a2")],
            held_allow: vec![],
        })
        .await
        .expect("event ok");
    assert_eq!(runtime.surface.mode, "approval");
    assert!(
        !runtime.surface.approval_expanded,
        "a new batch must reset the expansion"
    );
    runtime
        .handle_server_event(ServerEvent::BatchApprovalRequested {
            session_id: "s-1".into(),
            items: vec![],
            held_allow: vec![],
        })
        .await
        .expect("empty batch clears the prompt");
    assert_eq!(runtime.surface.mode, "insert");
}

#[tokio::test]
async fn toggle_panel_works_for_lua_registered_custom_panel() {
    let (_dir, mut runtime, _rx) = make_runtime().await;

    // Register a custom panel through the user-config path.
    let cfg_dir = tempfile::tempdir().unwrap();
    let cfg = cfg_dir.path().join("test.lua");
    std::fs::write(
        &cfg,
        r#"rb.ui.panel.register("notes", { label = "Notes" })"#,
    )
    .unwrap();
    runtime.lua.run_test_file(&cfg).unwrap();
    assert!(
        runtime
            .lua
            .registries
            .panels
            .lock()
            .unwrap()
            .contains("notes")
    );

    // A registry panel toggles into and back out of the hidden set.
    runtime
        .dispatch_action(UiAction::TogglePanel {
            panel: "notes".into(),
        })
        .await
        .unwrap();
    assert!(runtime.surface.hidden_panels.contains("notes"));
    runtime
        .dispatch_action(UiAction::TogglePanel {
            panel: "notes".into(),
        })
        .await
        .unwrap();
    assert!(!runtime.surface.hidden_panels.contains("notes"));
}

#[tokio::test]
async fn toggle_unknown_panel_is_ignored_with_diagnostic() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    let before = runtime.diagnostics.all().len();

    runtime
        .dispatch_action(UiAction::TogglePanel {
            panel: "ghost".into(),
        })
        .await
        .unwrap();

    assert!(!runtime.surface.hidden_panels.contains("ghost"));
    assert!(
        runtime.diagnostics.all().len() > before,
        "toggling an unregistered panel should raise a diagnostic"
    );
}

#[cfg(test)]
#[path = "dynamic_layout_tests.rs"]
mod dynamic_layout_tests;
#[path = "mouse_tests.rs"]
mod mouse_tests;

#[tokio::test]
async fn when_predicate_false_hides_panel_and_error_fails_open() {
    let (_dir, runtime, _rx) = make_runtime().await;

    let cfg_dir = tempfile::tempdir().unwrap();
    let cfg = cfg_dir.path().join("test.lua");
    std::fs::write(
        &cfg,
        r#"
            rb.ui.layout.register("gated", {
              root = {
                direction = "vertical",
                children = {
                  { panel = "transcript", grow = 1 },
                  { panel = "shown",  height = 3, when = function(_) return true end },
                  { panel = "hidden", height = 3, when = function(_) return false end },
                  { panel = "broken", height = 3, when = function(_) error("boom") end },
                },
              },
            })
        "#,
    )
    .unwrap();
    runtime.lua.run_test_file(&cfg).unwrap();

    let hidden = runtime.when_hidden_panels("gated");
    let rects = runtime
        .lua
        .registries
        .layouts
        .lock()
        .unwrap()
        .solve_with_hidden("gated", Rect::new(0, 0, 80, 24), &hidden)
        .unwrap();
    assert!(
        !rects.contains_key("hidden"),
        "false predicate hides the panel"
    );
    assert!(
        rects.contains_key("shown"),
        "true predicate keeps the panel visible"
    );
    assert!(
        rects.contains_key("broken"),
        "erroring predicate fails open"
    );
}

#[tokio::test]
async fn layout_leaf_predicates_are_occurrence_local() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    let cfg_dir = tempfile::tempdir().unwrap();
    let cfg = cfg_dir.path().join("test.lua");
    std::fs::write(
        &cfg,
        r#"
        rb.ui.layout.register('complementary', {root={children={
            {panel='input',height=3,when=function(s) return not s.transcript.streaming.waiting end},
            {panel='input',height=5,when=function(s) return s.transcript.streaming.waiting end},
        }}})
        rb.ui.layout.register('exclusive', {root={children={
            {container={panel='input',height=3,when=function(s)
                assert(s.transcript ~= nil); return true end},
                when=function(s) assert(s.transcript == nil); return s.conversation_empty end},
            {container={panel='input',height=5,when=function(s)
                return s.transcript.streaming.waiting end},
                when=function(s) return not s.conversation_empty end},
        }}})
    "#,
    )
    .unwrap();
    runtime.lua.run_test_file(&cfg).unwrap();
    for waiting in [false, true] {
        runtime.snapshot.transcript.streaming.waiting = waiting;
        for layout in ["complementary", "exclusive"] {
            let mut hidden = runtime.when_hidden_panels(layout);
            assert!(!hidden.contains("input"));
            let layouts = runtime.lua.registries.layouts.lock().unwrap();
            let rects = layouts
                .solve_measured_checked(layout, Rect::new(0, 0, 80, 24), &hidden, &mut |_, _| None)
                .expect("exclusive occurrences are not duplicates")
                .unwrap();
            assert_eq!(rects.len(), 1);
            assert!(rects.contains_key("input"));
            if layout == "complementary" {
                assert_eq!(rects["input"].height, if waiting { 5 } else { 3 });
            }
            hidden.insert("input".into());
            assert!(
                layouts
                    .solve_with_hidden(layout, Rect::new(0, 0, 80, 24), &hidden)
                    .unwrap()
                    .is_empty(),
                "explicit user hide covers every occurrence"
            );
        }
    }
}

// -----------------------------------------------------------------------
// Float render node — anchor math, clamping, z-order
// -----------------------------------------------------------------------

fn float_with(
    anchor: crate::render_tree::FloatAnchor,
    width: crate::render_tree::FloatDim,
    height: crate::render_tree::FloatDim,
    x: i16,
    y: i16,
) -> crate::render_tree::FloatNode {
    crate::render_tree::FloatNode {
        id: None,
        anchor,
        x,
        y,
        width,
        height,
        z: 0,
        clear: true,
        child: Box::new(RenderNode::Text(TextNode {
            fg: None,
            bg: None,
            id: None,
            text: String::new(),
            style: None,
            min_width: None,
            caret: false,
        })),
        style: None,
    }
}

#[test]
fn float_center_anchor_centers_in_context() {
    use crate::render_tree::{FloatAnchor, FloatDim};
    let frame = Rect::new(0, 0, 100, 40);
    let f = float_with(
        FloatAnchor::Center,
        FloatDim::Cells(20),
        FloatDim::Cells(10),
        0,
        0,
    );
    let rect = super::resolve_float_rect(&f, frame, frame);
    assert_eq!(rect, Rect::new(40, 15, 20, 10));
}

#[test]
fn float_corner_anchors_pin_to_edges() {
    use crate::render_tree::{FloatAnchor, FloatDim};
    let ctx = Rect::new(0, 0, 100, 40);
    let w = FloatDim::Cells(20);
    let h = FloatDim::Cells(10);

    let tl = super::resolve_float_rect(&float_with(FloatAnchor::TopLeft, w, h, 0, 0), ctx, ctx);
    assert_eq!(tl, Rect::new(0, 0, 20, 10));

    let tr = super::resolve_float_rect(&float_with(FloatAnchor::TopRight, w, h, 0, 0), ctx, ctx);
    assert_eq!(tr, Rect::new(80, 0, 20, 10));

    let bl = super::resolve_float_rect(&float_with(FloatAnchor::BottomLeft, w, h, 0, 0), ctx, ctx);
    assert_eq!(bl, Rect::new(0, 30, 20, 10));

    let br = super::resolve_float_rect(&float_with(FloatAnchor::BottomRight, w, h, 0, 0), ctx, ctx);
    assert_eq!(br, Rect::new(80, 30, 20, 10));
}

#[test]
fn float_percent_dims_resolve_against_context() {
    use crate::render_tree::{FloatAnchor, FloatDim};
    let ctx = Rect::new(0, 0, 80, 20);
    let f = float_with(
        FloatAnchor::TopLeft,
        FloatDim::Percent(50),
        FloatDim::Percent(25),
        0,
        0,
    );
    let rect = super::resolve_float_rect(&f, ctx, ctx);
    assert_eq!(rect.width, 40);
    assert_eq!(rect.height, 5);
}

#[test]
fn float_offset_nudges_and_absolute_positions() {
    use crate::render_tree::{FloatAnchor, FloatDim};
    let ctx = Rect::new(10, 5, 100, 40);
    let w = FloatDim::Cells(20);
    let h = FloatDim::Cells(10);

    // Absolute: (x, y) are offsets from the context origin.
    let abs = super::resolve_float_rect(&float_with(FloatAnchor::Absolute, w, h, 3, 4), ctx, ctx);
    assert_eq!(abs, Rect::new(13, 9, 20, 10));

    // Top-left with an offset nudges the pinned corner.
    let tl = super::resolve_float_rect(&float_with(FloatAnchor::TopLeft, w, h, 2, 1), ctx, ctx);
    assert_eq!(tl, Rect::new(12, 6, 20, 10));
}

#[test]
fn float_oversized_clamps_to_frame() {
    use crate::render_tree::{FloatAnchor, FloatDim};
    let frame = Rect::new(0, 0, 30, 10);
    // Request bigger than the frame and pushed off the right edge.
    let f = float_with(
        FloatAnchor::TopLeft,
        FloatDim::Cells(200),
        FloatDim::Cells(200),
        500,
        500,
    );
    let rect = super::resolve_float_rect(&f, frame, frame);
    assert!(rect.width <= frame.width && rect.height <= frame.height);
    assert!(rect.right() <= frame.right() && rect.bottom() <= frame.bottom());
    assert_eq!(rect, Rect::new(0, 0, 30, 10));
}

#[test]
fn draw_floats_renders_higher_z_on_top() {
    let theme = test_theme_registry();
    let mut terminal = ratatui::Terminal::new(TestBackend::new(4, 1)).unwrap();

    // Two floats over the same cell; the higher-z one must win.
    let low = super::DeferredFloat {
        node: crate::render_tree::FloatNode {
            id: None,
            anchor: crate::render_tree::FloatAnchor::TopLeft,
            x: 0,
            y: 0,
            width: crate::render_tree::FloatDim::Cells(4),
            height: crate::render_tree::FloatDim::Cells(1),
            z: 0,
            clear: true,
            child: Box::new(RenderNode::Text(TextNode {
                fg: None,
                bg: None,
                id: None,
                text: "LLLL".to_string(),
                style: None,
                min_width: None,
                caret: false,
            })),
            style: None,
        },
        context: Rect::new(0, 0, 4, 1),
        src: None,
    };
    let high = super::DeferredFloat {
        node: crate::render_tree::FloatNode {
            z: 10,
            child: Box::new(RenderNode::Text(TextNode {
                fg: None,
                bg: None,
                id: None,
                text: "HHHH".to_string(),
                style: None,
                min_width: None,
                caret: false,
            })),
            ..low.node.clone()
        },
        context: Rect::new(0, 0, 4, 1),
        src: None,
    };

    // Deliberately pass the higher-z float first: the sort must still draw it last.
    let mut floats = vec![high, low];
    terminal
        .draw(|frame| {
            let area = frame.area();
            super::draw_floats(frame, area, &theme, &mut floats);
        })
        .unwrap();

    let buffer = terminal.backend().buffer();
    let row: String = (0..4).map(|x| buffer[(x, 0)].symbol()).collect();
    assert_eq!(row, "HHHH", "higher-z float should overwrite lower-z");
}

#[tokio::test]
async fn command_palette_renders_through_float_node() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.surface.modal_stack.push("command_palette".into());

    let mut terminal = ratatui::Terminal::new(TestBackend::new(60, 20)).unwrap();
    terminal
        .draw(|frame| {
            runtime.draw(frame).expect("draw ok");
        })
        .unwrap();

    // The bordered, centered palette leaves a rounded corner somewhere in the
    // buffer — enough to confirm the float+card path drew a modal.
    let buffer = terminal.backend().buffer();
    let mut found_border = false;
    for cell in buffer.content() {
        let s = cell.symbol();
        if s == "\u{256d}" || s == "\u{2570}" || s == "\u{2502}" {
            found_border = true;
            break;
        }
    }
    assert!(found_border, "command palette float should draw a border");
}

// ---------------------------------------------------------------------------
// `/model` in the input box
//
// The name argument completes inline as `provider/model`. Enter on a bare
// `/model` still opens the picker (issue #87): the popup takes Enter only for
// an argument being typed, never for the command alone.
// ---------------------------------------------------------------------------

/// The cached aggregate the daemon sends for `ListModels`: three providers,
/// the session on `zai/glm-5`, the catalog's figures for two of the models.
fn seed_model_list(runtime: &mut TuiRuntime) {
    runtime.snapshot.model.provider = Some("all".into());
    runtime.snapshot.model.models = vec![
        "anthropic/claude-sonnet-5-5".into(),
        "openai/gpt-6".into(),
        "zai/glm-5".into(),
        "zai/glm-pro".into(),
    ];
    runtime.snapshot.model.details = [
        (
            "zai/glm-5".to_string(),
            rb_ipc::ModelDetail {
                context_window: Some(200_000),
                input_per_mtok: Some(0.6),
                output_per_mtok: Some(2.2),
                reasoning: true,
                vision: false,
            },
        ),
        (
            "anthropic/claude-sonnet-5-5".to_string(),
            rb_ipc::ModelDetail {
                context_window: Some(1_000_000),
                input_per_mtok: Some(3.0),
                output_per_mtok: Some(15.0),
                reasoning: true,
                vision: true,
            },
        ),
    ]
    .into();
    // The daemon reports the current model bare.
    runtime.snapshot.provider.current = Some("zai".into());
    runtime.snapshot.model.current = Some("glm-5".into());
}

fn type_input(runtime: &mut TuiRuntime, text: &str) {
    runtime.surface.mode = "insert".into();
    runtime.surface.input.text = text.to_string();
    runtime.surface.input.cursor = text.len();
}

#[tokio::test]
async fn manual_model_arg_submit_switches_directly() {
    let (_dir, mut runtime, log) = make_runtime_logging().await;
    // A manually typed, provider-qualified name switches directly when the
    // list is not cached yet: nothing completes it, so Enter submits. Typing
    // the argument asked for the list on the way.
    type_input(&mut runtime, "/model zai/glm-5");

    runtime
        .handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
        .await
        .expect("handle enter");

    let requests = sent(&log).await;
    assert!(
        matches!(
            requests.first(),
            Some(ClientRequest::ListModels { provider: None })
        ),
        "the completion list is asked for once: {requests:?}"
    );
    match requests.last() {
        Some(ClientRequest::SetModel { model, .. }) => assert_eq!(model, "zai/glm-5"),
        other => panic!("expected SetModel, got {other:?}"),
    }
}

#[tokio::test]
async fn model_arg_completes_from_the_models_source() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    type_input(&mut runtime, "/model ");

    match runtime.autocomplete_context() {
        Some(AcContext::Argument {
            command, arg_index, ..
        }) => {
            assert_eq!(command, "model");
            assert_eq!(arg_index, 0);
        }
        _ => panic!("expected argument context past the space"),
    }
    assert!(
        matches!(
            runtime.arg_complete_source("model", 0),
            Some(ArgComplete::Source(ref source)) if source == "models"
        ),
        "the model name arg completes from the models source"
    );
    assert!(
        runtime.compute_autocomplete_items().is_empty(),
        "nothing completes before the daemon's list lands"
    );
}

#[tokio::test]
async fn model_arg_candidates_are_provider_slash_model_with_the_current_marked() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    seed_model_list(&mut runtime);
    type_input(&mut runtime, "/model ");

    let items = runtime.compute_autocomplete_items();
    let values: Vec<&str> = items.iter().map(|i| i.value.as_str()).collect();
    assert_eq!(
        values,
        [
            "anthropic/claude-sonnet-5-5",
            "openai/gpt-6",
            "zai/glm-5",
            "zai/glm-pro"
        ],
        "every provider's models, qualified"
    );
    assert!(
        items
            .iter()
            .all(|i| i.kind == "arg" && i.source == "models")
    );

    let describe = |value: &str| {
        items
            .iter()
            .find(|i| i.value == value)
            .unwrap()
            .description
            .clone()
    };
    assert_eq!(
        describe("zai/glm-5"),
        "\u{25cf} current  200k  $0.6/$2.2  reasoning",
        "the session's model is marked, then window, price and features"
    );
    assert_eq!(
        describe("anthropic/claude-sonnet-5-5"),
        "1m  $3/$15  reasoning  vision"
    );
    assert_eq!(
        describe("openai/gpt-6"),
        "",
        "an unknown model has no blurb"
    );
    assert!(
        !describe("zai/glm-pro").contains("current"),
        "only the session's own model is marked: a bare name two providers \
         share would mark both"
    );
}

#[tokio::test]
async fn model_arg_pro_finds_the_model_by_its_name() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    seed_model_list(&mut runtime);
    type_input(&mut runtime, "/model pro");
    assert_eq!(runtime.compute_autocomplete_matches(), ["zai/glm-pro"]);
}

#[tokio::test]
async fn model_arg_fuzzy_matches_the_provider_and_the_model_parts() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    seed_model_list(&mut runtime);

    // The provider part alone.
    type_input(&mut runtime, "/model zai");
    assert_eq!(
        runtime.compute_autocomplete_matches(),
        ["zai/glm-5", "zai/glm-pro"]
    );
    // Both parts, each abbreviated.
    type_input(&mut runtime, "/model an/son");
    assert_eq!(
        runtime.compute_autocomplete_matches(),
        ["anthropic/claude-sonnet-5-5"]
    );
    // A model typed in full leads the longer ones that contain it.
    type_input(&mut runtime, "/model zai/glm-5");
    assert_eq!(runtime.compute_autocomplete_matches()[0], "zai/glm-5");
}

#[tokio::test]
async fn model_arg_qualifies_a_list_of_one_provider() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    // A `ModelList` for one provider carries bare names.
    runtime.snapshot.model.provider = Some("zai".into());
    runtime.snapshot.model.models = vec!["glm-5".into(), "glm-pro".into()];
    runtime.snapshot.provider.current = Some("zai".into());
    runtime.snapshot.model.current = Some("glm-5".into());
    type_input(&mut runtime, "/model ");

    let items = runtime.compute_autocomplete_items();
    assert_eq!(
        items.iter().map(|i| i.value.as_str()).collect::<Vec<_>>(),
        ["zai/glm-5", "zai/glm-pro"]
    );
    assert!(items[0].description.contains("current"));
}

#[tokio::test]
async fn tab_on_a_model_fills_the_input_with_provider_slash_model() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    seed_model_list(&mut runtime);
    type_input(&mut runtime, "/model zai/glm-p");

    runtime
        .handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE))
        .await
        .expect("handle tab");

    assert_eq!(runtime.surface.input.text, "/model zai/glm-pro ");
    assert_eq!(
        runtime.surface.input.cursor,
        runtime.surface.input.text.len()
    );
}

#[tokio::test]
async fn enter_on_a_partial_model_fills_it_and_a_second_enter_switches() {
    let (_dir, mut runtime, rx) = make_runtime().await;
    seed_model_list(&mut runtime);
    type_input(&mut runtime, "/model glm-p");

    runtime
        .handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
        .await
        .expect("handle enter");
    assert_eq!(
        runtime.surface.input.text, "/model zai/glm-pro ",
        "the first Enter completes, a bare name included"
    );

    runtime
        .handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
        .await
        .expect("handle enter");
    match rx.await.expect("captured request") {
        ClientRequest::SetModel { model, .. } => assert_eq!(model, "zai/glm-pro"),
        other => panic!("expected SetModel, got {other:?}"),
    }
}

#[tokio::test]
async fn enter_on_a_model_typed_in_full_switches_with_the_list_cached() {
    let (_dir, mut runtime, rx) = make_runtime().await;
    seed_model_list(&mut runtime);
    // `zai/glm-5` is also the start of nothing else, but `zai/glm-pro`
    // matches loosely: the exact entry leads and Enter runs the line.
    type_input(&mut runtime, "/model zai/glm-5");

    runtime
        .handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
        .await
        .expect("handle enter");

    match rx.await.expect("captured request") {
        ClientRequest::SetModel { model, .. } => assert_eq!(model, "zai/glm-5"),
        other => panic!("expected SetModel, got {other:?}"),
    }
}

#[tokio::test]
async fn enter_on_a_bare_model_command_opens_the_picker_not_a_completion() {
    for line in ["/model", "/model "] {
        let (_dir, mut runtime, log) = make_runtime_logging().await;
        seed_model_list(&mut runtime);
        runtime.publish_input();
        type_input(&mut runtime, line);
        runtime
            .handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
            .await
            .expect("handle enter");
        runtime.sync_effects();
        assert_eq!(
            runtime.surface.input.text, "",
            "`{line}` ran as a command instead of completing a model"
        );
        assert!(
            runtime.lua_ui.overlays.iter().any(|o| o.spec.id == "model"),
            "`{line}` opened the model picker"
        );
        // No `SetModel` went out for the highlighted model.
        assert!(
            !sent(&log)
                .await
                .iter()
                .any(|r| matches!(r, ClientRequest::SetModel { .. })),
            "the popup did not choose a model for the user"
        );
    }
}

// -----------------------------------------------------------------------
// Bracketed paste
// -----------------------------------------------------------------------

/// True when no IPC request reaches the daemon within a short window.
pub(super) async fn nothing_sent(rx: tokio::sync::oneshot::Receiver<ClientRequest>) -> bool {
    tokio::time::timeout(Duration::from_millis(100), rx)
        .await
        .is_err()
}

#[tokio::test]
async fn paste_inserts_at_the_cursor_with_its_newlines() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.surface.mode = "insert".into();
    runtime.surface.input.text = "hello world".into();
    runtime.surface.input.cursor = 6;

    runtime.handle_paste("big\nwide ").await.expect("paste");

    assert_eq!(runtime.surface.input.text, "hello big\nwide world");
    assert_eq!(
        runtime.surface.input.cursor,
        "hello big\nwide ".len(),
        "the cursor ends up after the pasted text"
    );
}

// The bug this branch exists for: without bracketed paste the newlines of a
// pasted stack trace arrived as Enter, so its first line was sent and the
// rest was typed into the next message.
#[tokio::test]
async fn paste_with_newlines_never_submits() {
    let (_dir, mut runtime, rx) = make_runtime().await;
    runtime.surface.mode = "insert".into();
    let trace = "thread 'main' panicked at src/main.rs:4:5:\nboom\nstack backtrace:\n";

    runtime.handle_paste(trace).await.expect("paste");

    assert_eq!(
        runtime.surface.input.text, trace,
        "the whole paste, trailing newline included, stays in the input"
    );
    assert_eq!(runtime.surface.input.cursor, trace.len());
    assert!(
        runtime.snapshot.transcript.messages.is_empty(),
        "nothing may reach the transcript"
    );
    assert!(
        runtime.surface.deferred_commands.is_empty(),
        "nothing is deferred"
    );
    assert!(runtime.snapshot.queue.is_empty(), "nothing is queued");
    assert!(!runtime.is_agent_running(), "no turn was started");
    assert!(nothing_sent(rx).await, "a paste must not send a message");
}

#[tokio::test]
async fn paste_normalizes_crlf_and_cr_to_lf() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.surface.mode = "insert".into();

    // Terminals send CR for the line breaks of a paste; Windows text has CRLF.
    runtime
        .handle_paste("one\r\ntwo\rthree\nfour\r\n\r\nfive\r")
        .await
        .expect("paste");

    assert_eq!(
        runtime.surface.input.text,
        "one\ntwo\nthree\nfour\n\nfive\n"
    );
    assert_eq!(
        runtime.surface.input.cursor,
        runtime.surface.input.text.len()
    );
}

#[tokio::test]
async fn paste_keeps_the_cursor_on_a_character_boundary() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.surface.mode = "insert".into();
    runtime.surface.input.text = "aé".into();
    runtime.surface.input.cursor = 1;

    runtime.handle_paste("日本 👋").await.expect("paste");

    assert_eq!(runtime.surface.input.text, "a日本 👋é");
    let cursor = runtime.surface.input.cursor;
    assert_eq!(cursor, "a日本 👋".len());
    assert!(runtime.surface.input.text.is_char_boundary(cursor));
}

#[tokio::test]
async fn paste_in_normal_mode_goes_to_the_input_and_returns_to_insert() {
    let (_dir, mut runtime, rx) = make_runtime().await;
    runtime.surface.mode = "normal".into();
    runtime.surface.focus = Some("transcript".into());

    // "jjk" would move the transcript cursor if it were read as keys.
    runtime.handle_paste("jjk\nmore").await.expect("paste");

    assert_eq!(runtime.surface.input.text, "jjk\nmore");
    assert_eq!(runtime.surface.mode, "insert");
    assert_eq!(runtime.surface.focus, None);
    assert_eq!(runtime.surface.transcript_cursor, None);
    assert!(nothing_sent(rx).await);
}

// A pasted "y" must not approve a tool call. Before bracketed paste, every
// character of a paste was a key press, and approval mode binds y/s/a/n.
#[tokio::test]
async fn paste_in_approval_mode_answers_nothing() {
    let (_dir, mut runtime, rx) = make_runtime().await;
    runtime.surface.mode = "insert".into();
    runtime
        .handle_server_event(ServerEvent::BatchApprovalRequested {
            session_id: "s-1".into(),
            items: vec![BatchApprovalItem {
                tool_use_id: None,
                grants: None,
                cwd: None,
                approval_id: "ap-1".into(),
                tool_name: "shell".into(),
                args: serde_json::json!({ "cmd": "rm -rf /tmp/x" }),
                reason: "needs approval".into(),
                mode: "regular".into(),
                matched_rules: vec![],
                has_preview: false,
                preview: None,
                choices: Vec::new(),
                editable: None,
                served: false,
                auto_review: None,
            }],
            held_allow: vec![],
        })
        .await
        .unwrap();
    assert_eq!(runtime.surface.mode, "approval");

    runtime
        .handle_paste("y\nyes always\n")
        .await
        .expect("paste");

    assert_eq!(runtime.surface.mode, "approval", "still waiting for a key");
    assert_eq!(runtime.snapshot.approval.batch.len(), 1, "still pending");
    assert_eq!(
        runtime.surface.input.text, "",
        "the hidden input must not collect text the user cannot see"
    );
    assert!(
        nothing_sent(rx).await,
        "a paste must not answer an approval"
    );
}

#[tokio::test]
async fn paste_in_codeblock_mode_is_ignored() {
    use crate::state::CodeBlockSelection;
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.surface.mode = "codeblock".into();
    runtime.surface.mode_before_approval = Some("insert".into());
    runtime.surface.code_block_selection = Some(CodeBlockSelection {
        blocks: vec![("rust".into(), "fn main() {}".into())],
        highlight_index: 0,
    });

    // "q" cancels the mode and "j" moves the highlight when typed.
    runtime.handle_paste("qj\n").await.expect("paste");

    assert_eq!(runtime.surface.mode, "codeblock");
    assert!(runtime.surface.code_block_selection.is_some());
    assert_eq!(runtime.surface.input.text, "");
}

#[tokio::test]
async fn paste_in_search_mode_extends_the_query() {
    use rb_ipc::TranscriptMessage;
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime
        .snapshot
        .transcript
        .messages
        .push(TranscriptMessage::user_text("where is the needle"));
    runtime.surface.mode = "search".into();
    runtime.surface.search_input = "nee".into();

    runtime.handle_paste("dle\n").await.expect("paste");

    assert_eq!(runtime.surface.search_input, "needle");
    assert_eq!(
        runtime.surface.mode, "search",
        "the newline must not commit"
    );
    assert_eq!(runtime.surface.search_matches, vec![0], "matches update");
    assert_eq!(runtime.surface.input.text, "");
}

#[tokio::test]
async fn paste_in_the_command_palette_filters() {
    let (_dir, mut runtime, rx) = make_runtime().await;
    runtime.surface.mode = "insert".into();
    open_palette(&mut runtime).await;

    runtime.handle_paste("help\n").await.expect("paste");

    assert_eq!(
        runtime.lua_ui.windows.wins.len(),
        1,
        "the newline must not run a command"
    );
    assert_eq!(runtime.surface.input.text, "");
    assert!(nothing_sent(rx).await);
}

#[tokio::test]
async fn paste_in_an_open_picker_lands_in_its_query_not_the_input() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.surface.mode = "insert".into();
    runtime.surface.input.text = "see @".into();
    runtime.surface.input.cursor = 5;
    runtime.pump_ui_effects().await.unwrap();
    runtime
        .lua
        .raw()
        .load(
            r#"rb.ui.picker.open({
                id = "mention", title = "Files",
                items = { { label = "src/main.rs" }, { label = "Cargo.toml" } },
                on_select = function() end,
            })"#,
        )
        .exec()
        .unwrap();
    runtime.pump_ui_effects().await.unwrap();

    runtime.handle_paste("main.rs\n").await.expect("paste");

    let picker = runtime.lua_ui.overlays.first().expect("picker open");
    assert_eq!(picker.query, "main.rs");
    // The query is the picker's own line: the input keeps the `@` and
    // nothing more, and choosing is what puts the path in.
    assert_eq!(runtime.surface.input.text, "see @");
    assert_eq!(runtime.surface.input.cursor, "see @".len());
}

/// A picker of one file, opened with the flags under test. `extra` joins the
/// spec after the fields every test here needs.
async fn query_picker(runtime: &mut TuiRuntime, extra: &str) {
    runtime
        .lua
        .raw()
        .load(format!(
            r#"rb.ui.picker.open({{
                id = "mention", title = "Files",
                items = {{ {{ label = "src/main.rs" }}, {{ label = "Cargo.toml" }} }},
                on_select = function() end,
                on_cancel = function(ctx)
                  cancelled = {{ query = ctx.query, reason = ctx.reason }}
                end,
                {extra}
            }})"#
        ))
        .exec()
        .unwrap();
    runtime.pump_ui_effects().await.unwrap();
}

#[tokio::test]
async fn backspace_on_an_empty_query_cancels_a_picker_that_asks_for_it() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    query_picker(
        &mut runtime,
        "cancel_on_empty_backspace = true,\n        on_query = function(q) end,",
    )
    .await;
    runtime
        .handle_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE))
        .await
        .unwrap();
    runtime.pump_ui_effects().await.unwrap();
    assert!(
        runtime.lua_ui.overlays.is_empty(),
        "the picker closed on the empty query"
    );
    assert_eq!(
        runtime.lua.eval_json("return cancelled").unwrap(),
        serde_json::json!({ "query": "", "reason": "backspace" }),
        "the cancel names how it ended"
    );
}

#[tokio::test]
async fn backspace_on_an_empty_query_leaves_a_plain_picker_open() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    query_picker(&mut runtime, "").await;
    runtime
        .handle_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE))
        .await
        .unwrap();
    runtime.pump_ui_effects().await.unwrap();
    assert_eq!(
        runtime.lua_ui.overlays.len(),
        1,
        "a picker that did not ask stays open"
    );
    assert_eq!(
        runtime.lua.eval_json("return cancelled").unwrap(),
        serde_json::json!(null),
        "nothing was cancelled"
    );
}

#[tokio::test]
async fn backspace_edits_a_query_and_the_edits_fire_on_query_once_each() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime
        .lua
        .raw()
        .load(
            r#"queries = {}
            rb.ui.picker.open({
                id = "mention", title = "Files",
                items = { { label = "src/main.rs" }, { label = "Cargo.toml" } },
                on_select = function() end,
                on_query = function(query) queries[#queries + 1] = query end,
            })"#,
        )
        .exec()
        .unwrap();
    runtime.pump_ui_effects().await.unwrap();
    for c in ['a', 'b'] {
        runtime
            .handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE))
            .await
            .unwrap();
    }
    runtime
        .handle_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE))
        .await
        .unwrap();
    runtime.pump_ui_effects().await.unwrap();
    assert_eq!(
        runtime.lua.eval_json("return queries").unwrap(),
        serde_json::json!(["a", "ab", "a"]),
        "one call per change, never per frame"
    );
    assert_eq!(runtime.lua_ui.overlays[0].query, "a");
}

#[tokio::test]
async fn a_picker_without_on_query_types_along_with_no_lua_to_run() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    query_picker(&mut runtime, "cancel_on_empty_backspace = true,").await;
    runtime
        .handle_key(KeyEvent::new(KeyCode::Char('z'), KeyModifiers::NONE))
        .await
        .unwrap();
    runtime
        .handle_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE))
        .await
        .unwrap();
    runtime.pump_ui_effects().await.unwrap();
    assert_eq!(runtime.lua_ui.overlays.len(), 1, "still open");
    assert_eq!(runtime.lua_ui.overlays[0].query, "", "typed and backspaced");
    assert_eq!(
        runtime.lua.eval_json("return cancelled").unwrap(),
        serde_json::json!(null),
        "the backspace over the emptied query cancels only the next time"
    );
    runtime
        .handle_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE))
        .await
        .unwrap();
    runtime.pump_ui_effects().await.unwrap();
    assert!(runtime.lua_ui.overlays.is_empty(), "now it cancelled");
    assert_eq!(
        runtime.lua.eval_json("return cancelled").unwrap(),
        serde_json::json!({ "query": "", "reason": "backspace" })
    );
}

#[tokio::test]
async fn esc_and_ctrl_c_cancel_with_the_reason_named() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    query_picker(&mut runtime, "").await;
    runtime
        .handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
        .await
        .unwrap();
    runtime.pump_ui_effects().await.unwrap();
    assert!(runtime.lua_ui.overlays.is_empty());

    query_picker(&mut runtime, "").await;
    runtime
        .handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL))
        .await
        .unwrap();
    runtime.pump_ui_effects().await.unwrap();
    assert!(runtime.lua_ui.overlays.is_empty());
    assert_eq!(
        runtime.lua.eval_json("return cancelled").unwrap(),
        serde_json::json!({ "query": "", "reason": "cancel" })
    );
}

#[tokio::test]
async fn paste_drops_a_half_typed_key_sequence() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.surface.mode = "normal".into();
    // "g" is the first key of "gg" and leaves the sequence pending.
    runtime
        .handle_key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::NONE))
        .await
        .unwrap();
    assert!(!runtime.key_buf.as_slice().is_empty());

    runtime.handle_paste("text").await.expect("paste");

    assert!(runtime.key_buf.as_slice().is_empty());
}

#[tokio::test]
async fn paste_past_the_input_limit_is_refused_and_says_why() {
    let (_dir, mut runtime, rx) = make_runtime().await;
    runtime.surface.mode = "insert".into();
    let existing = "x".repeat(super::paste::MAX_INPUT_BYTES - 10);
    runtime.surface.input.text = existing.clone();
    runtime.surface.input.cursor = existing.len();

    runtime.handle_paste("eleven bytes").await.expect("paste");

    assert_eq!(
        runtime.surface.input.text.len(),
        existing.len(),
        "the buffer is left as it was, not truncated"
    );
    let notice = runtime
        .snapshot
        .transcript
        .messages
        .last()
        .map(clipboard::extract_message_text)
        .unwrap_or_default();
    assert!(
        notice.contains("paste not inserted") && notice.contains("@path"),
        "the user must be told, and told what to do instead: {notice:?}"
    );
    assert!(nothing_sent(rx).await);

    // Right at the limit still fits.
    runtime.handle_paste("ten bytes!").await.expect("paste");
    assert_eq!(
        runtime.surface.input.text.len(),
        super::paste::MAX_INPUT_BYTES
    );
}

// A paste that completes `/command ` drops the user into argument position,
// exactly as typing it would: the argument values are requested right away.
#[tokio::test]
async fn paste_of_a_command_prefix_requests_argument_values() {
    let (_dir, mut runtime, rx) = make_runtime().await;
    runtime.surface.mode = "insert".into();

    runtime.handle_paste("/mode ").await.expect("paste");

    assert_eq!(runtime.surface.input.text, "/mode ");
    match tokio::time::timeout(Duration::from_millis(100), rx)
        .await
        .expect("argument values should be requested")
        .expect("request capture should complete")
    {
        ClientRequest::ListPermissionModes { .. } => {}
        other => panic!("expected ListPermissionModes, got {other:?}"),
    }
}

// End to end through the frame: a paste far larger than the panel can show
// must draw inside the render deadline and leave the panel working.
#[tokio::test]
async fn large_paste_draws_without_tripping_the_render_deadline() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.surface.mode = "insert".into();
    let line = "the quick brown fox jumps over the lazy dog 0123456789 abcdefghij\r";
    // 3.3 MB over 50k lines: the Lua wrap this replaced took over a second
    // for a third of that and was cut off by the deadline.
    runtime
        .handle_paste(&line.repeat(50_000))
        .await
        .expect("paste");
    runtime.handle_paste("last line").await.expect("paste");

    let mut terminal = ratatui::Terminal::new(TestBackend::new(100, 30)).unwrap();
    terminal
        .draw(|f| runtime.draw(f).expect("draw ok"))
        .unwrap();

    let errors: Vec<String> = runtime
        .diagnostics
        .all()
        .iter()
        .map(|d| d.message.clone())
        .collect();
    assert!(errors.is_empty(), "renderer errors: {errors:?}");

    let buffer = terminal.backend().buffer().clone();
    let screen: String = (0..buffer.area.height)
        .map(|y| {
            (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
                + "\n"
        })
        .collect();
    assert!(
        screen.contains("last line"),
        "the end of the paste, where the cursor is, must be in view: {screen}"
    );
    assert!(
        screen.contains("row 50001/50001"),
        "the panel must say how much is out of view: {screen}"
    );

    // The cursor still moves through the buffer.
    let end = runtime.surface.input.cursor;
    runtime
        .dispatch_action(UiAction::Input(InputAction::MoveUp))
        .await
        .expect("move up");
    assert!(runtime.surface.input.cursor < end);
}

// -----------------------------------------------------------------------
// Mouse capture option
// -----------------------------------------------------------------------

/// The text of the last transcript message.
fn last_transcript_text(runtime: &TuiRuntime) -> String {
    runtime
        .snapshot
        .transcript
        .messages
        .last()
        .map(clipboard::extract_message_text)
        .unwrap_or_default()
}

#[tokio::test]
async fn mouse_capture_is_wanted_by_default_and_ui_lua_turns_it_off() {
    let (_dir, runtime, _rx) = make_runtime().await;
    assert!(runtime.mouse_wanted());

    let cfg_dir = tempfile::tempdir().unwrap();
    let cfg = cfg_dir.path().join("test.lua");
    std::fs::write(&cfg, "rb.ui.mouse.disable()\n").unwrap();
    runtime.lua.run_test_file(&cfg).unwrap();

    assert!(
        !runtime.mouse_wanted(),
        "the TUI must start without mouse capture when test.lua disables it"
    );
}

#[tokio::test]
async fn mouse_command_toggles_and_sets_capture() {
    let (_dir, mut runtime, _rx) = make_runtime().await;

    runtime
        .execute_command("/mouse", "s-1".into())
        .await
        .expect("/mouse");
    assert!(!runtime.mouse_wanted(), "bare /mouse toggles it off");
    assert!(msg_texts(&runtime)[0].contains("mouse capture off"));

    runtime
        .execute_command("/mouse", "s-1".into())
        .await
        .expect("/mouse");
    assert!(runtime.mouse_wanted(), "and back on");
    assert!(msg_texts(&runtime)[0].contains("mouse capture on"));
    assert!(runtime.snapshot.transcript.messages.is_empty());

    runtime
        .execute_command("/mouse off", "s-1".into())
        .await
        .expect("/mouse off");
    assert!(!runtime.mouse_wanted());
    runtime
        .execute_command("/mouse off", "s-1".into())
        .await
        .expect("/mouse off");
    assert!(!runtime.mouse_wanted(), "off is not a toggle");

    runtime
        .execute_command("/mouse on", "s-1".into())
        .await
        .expect("/mouse on");
    assert!(runtime.mouse_wanted());
}

#[tokio::test]
async fn mouse_command_with_an_unknown_argument_changes_nothing() {
    let (_dir, mut runtime, _rx) = make_runtime().await;

    runtime
        .execute_command("/mouse sideways", "s-1".into())
        .await
        .expect("/mouse sideways");

    assert!(runtime.mouse_wanted(), "option left alone");
    let answer = runtime.snapshot.transcript.messages.last().unwrap();
    let text = format!("{:?}", answer.content);
    assert!(text.contains("usage: /mouse [on|off]"), "{text}");
}

#[test]
fn mouse_named_actions_resolve_for_command_results() {
    assert!(matches!(
        resolve_named_action("mouse.toggle"),
        Some(UiAction::SetMouseCapture { enabled: None })
    ));
    assert!(matches!(
        resolve_named_action("mouse.on"),
        Some(UiAction::SetMouseCapture {
            enabled: Some(true)
        })
    ));
    assert!(matches!(
        resolve_named_action("mouse.off"),
        Some(UiAction::SetMouseCapture {
            enabled: Some(false)
        })
    ));
    assert!(resolve_named_action("mouse.sideways").is_none());
}

// A key could not run a slash command: the action had to be an id from the
// built-in table.
#[tokio::test]
async fn a_key_bound_to_a_slash_command_runs_it() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    let cfg_dir = tempfile::tempdir().unwrap();
    let cfg = cfg_dir.path().join("test.lua");
    std::fs::write(&cfg, "rb.ui.keymap.set('insert', '<F9>', '/layout')\n").unwrap();
    runtime.lua.run_test_file(&cfg).unwrap();
    runtime.surface.mode = "insert".into();

    runtime
        .handle_key(KeyEvent::new(KeyCode::F(9), KeyModifiers::NONE))
        .await
        .unwrap();

    runtime.pump_ui_effects().await.unwrap();
    let opened = runtime.lua_ui.overlays.last();
    assert!(
        opened.is_some_and(|p| p.spec.title == "Layout"),
        "/layout ran and opened the layout picker"
    );
}

#[tokio::test]
async fn a_bound_command_waits_for_the_turn_as_a_typed_one_does() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    register_compact(&mut runtime).await;
    runtime.snapshot.transcript.streaming.waiting = true;

    runtime
        .dispatch_action(UiAction::Command {
            line: "/compact".into(),
        })
        .await
        .unwrap();

    assert_eq!(runtime.surface.deferred_commands, ["/compact"]);
}

#[tokio::test]
async fn the_ui_actions_of_the_builtin_table_act() {
    let (_dir, mut runtime, _rx) = make_runtime().await;

    runtime
        .dispatch_action(resolve_named_action("show_help").unwrap())
        .await
        .unwrap();
    runtime.pump_ui_effects().await.unwrap();
    assert_eq!(runtime.lua_ui.windows.wins.len(), 1);
    assert!(
        resolve_named_action("show_ui_diagnostics").is_none(),
        "/health's UI tab took the UI diagnostics"
    );
}

// -----------------------------------------------------------------------
// Search query in the input panel
// -----------------------------------------------------------------------

// The search query's cursor was handed to the panel as a character count,
// while the panel treats it as a byte offset: after a non-ASCII query the
// cursor was drawn one cell short for every multi-byte character.
#[tokio::test]
async fn search_query_cursor_sits_after_a_non_ascii_query() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.surface.mode = "search".into();
    runtime.surface.search_input = "héllo".into();

    let mut terminal = ratatui::Terminal::new(TestBackend::new(60, 20)).unwrap();
    terminal
        .draw(|f| runtime.draw(f).expect("draw ok"))
        .unwrap();

    let state = runtime
        .surface
        .panel_state
        .get("input")
        .expect("input panel state");
    let area_x = 0;
    // Border, prompt plus visual space, then the five cells of the query.
    assert_eq!(
        state.get("cursor_x").and_then(|v| v.as_u64()),
        Some(area_x + 1 + 2 + 5),
        "cursor must sit after the query: {state}"
    );
}

// -----------------------------------------------------------------------
// Large queued input
// -----------------------------------------------------------------------

// Paste a log while the agent is busy and press Enter: the daemon holds the
// message and lists it back. Its card is rebuilt and drawn on every frame, so
// it must hold a preview, not megabytes.
#[tokio::test]
async fn large_queued_paste_is_drawn_as_a_preview() {
    use rb_ipc::Delivery;
    let (_dir, mut runtime, log) = make_runtime_logging().await;
    runtime.surface.mode = "insert".into();
    simulate_turn_in_progress(&mut runtime);

    let text = (1..=20_000)
        .map(|i| format!("log line {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    runtime.handle_paste(&text).await.expect("paste");
    runtime
        .dispatch_action(UiAction::Input(InputAction::Submit))
        .await
        .expect("submit");
    let requests = sent(&log).await;
    assert_eq!(
        submitted(&requests[0]).0,
        text,
        "the daemon gets the whole message"
    );
    runtime
        .handle_server_event(ServerEvent::InputQueue {
            session_id: "s-1".into(),
            items: vec![queued("a", 1, Delivery::Steer, &text)],
        })
        .await
        .unwrap();

    let mut terminal = ratatui::Terminal::new(TestBackend::new(100, 30)).unwrap();
    terminal
        .draw(|f| runtime.draw(f).expect("draw ok"))
        .unwrap();

    let errors: Vec<String> = runtime
        .diagnostics
        .all()
        .iter()
        .map(|d| d.message.clone())
        .collect();
    assert!(errors.is_empty(), "renderer errors: {errors:?}");

    let view = &runtime.snapshot.queued_messages[0];
    assert_eq!(view.text.lines().count(), 5, "five lines of preview");
    assert_eq!(view.hidden_lines, 19_995);

    let buffer = terminal.backend().buffer().clone();
    let screen: String = (0..buffer.area.height)
        .map(|y| {
            (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
                + "\n"
        })
        .collect();
    assert!(screen.contains("log line 1"), "{screen}");
    assert!(screen.contains("… 19995 more lines"), "{screen}");
}

// -----------------------------------------------------------------------
// Control characters never reach the terminal
// -----------------------------------------------------------------------

#[test]
fn scrub_blanks_cells_holding_control_characters() {
    use ratatui::buffer::Buffer;
    let mut buffer = Buffer::empty(Rect::new(0, 0, 6, 1));
    for (x, symbol) in ["a", "\t", "\u{1b}", "c", "\r\n", "日"].iter().enumerate() {
        buffer[(x as u16, 0)].set_symbol(symbol);
    }

    super::render::scrub_control_cells(&mut buffer);

    let symbols: Vec<&str> = (0..6).map(|x| buffer[(x, 0)].symbol()).collect();
    assert_eq!(symbols, vec!["a", " ", " ", "c", " ", "日"]);
}

// ratatui draws a tab or an ESC found in a span into a cell of its own, and
// the backend then writes that byte to the terminal: "\u{1b}c" resets it.
// Assistant and tool output can carry both.
#[tokio::test]
async fn draw_never_leaves_a_control_character_in_a_cell() {
    use rb_ipc::{ContentBlock, Role, TranscriptMessage};
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.surface.mode = "insert".into();
    runtime
        .snapshot
        .transcript
        .messages
        .push(TranscriptMessage {
            id: "a-1".into(),
            role: Role::Assistant,
            content: vec![ContentBlock::Text {
                text: "ansi \u{1b}[31mred\u{1b}[0m and a reset \u{1b}c and a bell \u{7}.".into(),
            }],
            created_at: 0,
        });
    // Not through the paste handler, which would strip these: history and
    // dictation can also fill the input.
    runtime.surface.input.text = "tab\there esc\u{1b}c".into();
    runtime.surface.input.cursor = 0;
    runtime.snapshot.daemon.status = "status\twith\ttabs".into();

    let mut terminal = ratatui::Terminal::new(TestBackend::new(80, 20)).unwrap();
    terminal
        .draw(|f| runtime.draw(f).expect("draw ok"))
        .unwrap();

    let buffer = terminal.backend().buffer().clone();
    let offenders: Vec<String> = buffer
        .content
        .iter()
        .filter(|cell| cell.symbol().contains(char::is_control))
        .map(|cell| format!("{:?}", cell.symbol()))
        .collect();
    assert!(
        offenders.is_empty(),
        "control characters would be written to the terminal: {offenders:?}"
    );
    let screen: String = buffer.content.iter().map(|cell| cell.symbol()).collect();
    assert!(screen.contains("red"), "the text itself is still drawn");
}

// -----------------------------------------------------------------------
// Shifted text and chords across keyboard reporting modes
// -----------------------------------------------------------------------

/// What crossterm reports for the key that types `shifted` in each mode a
/// terminal may be in. `base` is the unshifted key on a US layout.
struct Reports {
    /// Legacy and "disambiguate": the shifted char, SHIFT only on capitals.
    legacy: KeyEvent,
    /// Kitty with alternate keys: the shifted char, SHIFT cleared.
    alternate_keys: KeyEvent,
    /// Kitty report-all-keys: the base key plus SHIFT.
    base_plus_shift: KeyEvent,
}

fn reports(shifted: char, base: char) -> Reports {
    let legacy_mods = if shifted.is_uppercase() {
        KeyModifiers::SHIFT
    } else {
        KeyModifiers::NONE
    };
    Reports {
        legacy: KeyEvent::new(KeyCode::Char(shifted), legacy_mods),
        alternate_keys: KeyEvent::new(KeyCode::Char(shifted), KeyModifiers::NONE),
        base_plus_shift: KeyEvent::new(KeyCode::Char(base), KeyModifiers::SHIFT),
    }
}

fn all_modes(shifted: char, base: char) -> Vec<(&'static str, KeyEvent)> {
    let r = reports(shifted, base);
    vec![
        ("legacy", r.legacy),
        ("alternate keys", r.alternate_keys),
        ("base plus shift", r.base_plus_shift),
    ]
}

#[test]
fn typed_capital_is_one_chord_in_every_reporting_mode() {
    for (mode, event) in all_modes('H', 'h') {
        let chord = key_event_to_chord(event).unwrap();
        assert_eq!(chord.key, "h", "{mode}");
        assert!(chord.shift, "{mode}");
        assert!(!chord.ctrl && !chord.alt, "{mode}");
        assert_eq!(chord_to_char(&chord), Some('H'), "{mode}");
    }
}

#[test]
fn typed_lowercase_stays_lowercase_in_every_reporting_mode() {
    let event = KeyEvent::new(KeyCode::Char('h'), KeyModifiers::NONE);
    let chord = key_event_to_chord(event).unwrap();
    assert!(!chord.shift);
    assert_eq!(chord_to_char(&chord), Some('h'));
}

#[test]
fn typed_shifted_symbol_is_one_chord_in_every_reporting_mode() {
    for (shifted, base) in [
        ('!', '1'),
        ('@', '2'),
        ('#', '3'),
        ('$', '4'),
        ('%', '5'),
        ('^', '6'),
        ('&', '7'),
        ('*', '8'),
        ('(', '9'),
        (')', '0'),
        ('_', '-'),
        ('+', '='),
        ('{', '['),
        ('}', ']'),
        ('|', '\\'),
        (':', ';'),
        ('"', '\''),
        ('<', ','),
        ('>', '.'),
        ('?', '/'),
        ('~', '`'),
    ] {
        for (mode, event) in all_modes(shifted, base) {
            let chord = key_event_to_chord(event).unwrap();
            assert_eq!(chord.key, shifted.to_string(), "{shifted} in {mode}");
            assert!(!chord.shift, "{shifted} in {mode}");
            assert_eq!(chord_to_char(&chord), Some(shifted), "{shifted} in {mode}");
            assert_eq!(
                typed_char(
                    match event.code {
                        KeyCode::Char(c) => c,
                        _ => unreachable!(),
                    },
                    event.modifiers
                ),
                shifted,
                "{shifted} in {mode}"
            );
        }
    }
}

#[test]
fn shifted_symbol_reported_with_a_stray_shift_bit_still_types_itself() {
    let event = KeyEvent::new(KeyCode::Char('!'), KeyModifiers::SHIFT);
    let chord = key_event_to_chord(event).unwrap();
    assert_eq!(chord.key, "!");
    assert!(!chord.shift);
    assert_eq!(chord_to_char(&chord), Some('!'));
}

#[test]
fn non_ascii_capital_round_trips() {
    for (mode, event) in all_modes('É', 'é') {
        let chord = key_event_to_chord(event).unwrap();
        assert_eq!(chord.key, "é", "{mode}");
        assert!(chord.shift, "{mode}");
        assert_eq!(chord_to_char(&chord), Some('É'), "{mode}");
    }
}

#[test]
fn modified_capital_keeps_its_modifiers_and_types_nothing() {
    // Ctrl+Shift+Y arrives as the base key plus both bits.
    let event = KeyEvent::new(
        KeyCode::Char('y'),
        KeyModifiers::CONTROL | KeyModifiers::SHIFT,
    );
    let chord = key_event_to_chord(event).unwrap();
    assert_eq!(chord, crate::keymap::parse_chord("ctrl-shift-y").unwrap());
    assert!(chord_to_char(&chord).is_none());
    // Alt+Shift+1 keeps its base key: there is no `!` to type.
    let event = KeyEvent::new(KeyCode::Char('1'), KeyModifiers::ALT | KeyModifiers::SHIFT);
    let chord = key_event_to_chord(event).unwrap();
    assert_eq!(chord.key, "1");
    assert!(chord.alt && chord.shift);
    assert!(chord_to_char(&chord).is_none());
}

#[test]
fn typed_char_folds_the_shift_bit_for_picker_filters() {
    assert_eq!(typed_char('h', KeyModifiers::SHIFT), 'H');
    assert_eq!(typed_char('H', KeyModifiers::SHIFT), 'H');
    assert_eq!(typed_char('H', KeyModifiers::NONE), 'H');
    assert_eq!(typed_char('h', KeyModifiers::NONE), 'h');
    assert_eq!(typed_char('1', KeyModifiers::SHIFT), '!');
    assert_eq!(typed_char('!', KeyModifiers::NONE), '!');
    // Not a letter or a US symbol: unchanged.
    assert_eq!(typed_char('5', KeyModifiers::NONE), '5');
    assert_eq!(typed_char('ß', KeyModifiers::SHIFT), 'ß');
}

#[tokio::test]
async fn insert_mode_keeps_case_and_shifted_symbols_in_every_reporting_mode() {
    let text = "Hello WORLD Abc !@#$%^&*()_+{}|:\"<>?~ x1";
    let modes: [(&str, ReportFn); 3] = [
        ("legacy", |c| {
            let mods = if c.is_uppercase() {
                KeyModifiers::SHIFT
            } else {
                KeyModifiers::NONE
            };
            KeyEvent::new(KeyCode::Char(c), mods)
        }),
        ("alternate keys", |c| {
            KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)
        }),
        ("base plus shift", |c| {
            let base = US_BASE
                .iter()
                .find(|(shifted, _)| *shifted == c)
                .map(|(_, base)| *base)
                .or_else(|| c.to_lowercase().next().filter(|l| *l != c));
            match base {
                Some(b) => KeyEvent::new(KeyCode::Char(b), KeyModifiers::SHIFT),
                None => KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE),
            }
        }),
    ];
    for (mode, to_event) in modes {
        let (_dir, mut runtime, _rx) = make_runtime().await;
        runtime.surface.mode = "insert".into();
        for c in text.chars() {
            runtime.handle_key(to_event(c)).await.unwrap();
        }
        assert_eq!(runtime.surface.input.text, text, "{mode}");
        assert_eq!(runtime.surface.input.cursor, text.len(), "{mode}");
    }
}

type ReportFn = fn(char) -> KeyEvent;

/// (shifted, base) pairs for the report-all-keys mode in the test above.
const US_BASE: &[(char, char)] = &[
    ('!', '1'),
    ('@', '2'),
    ('#', '3'),
    ('$', '4'),
    ('%', '5'),
    ('^', '6'),
    ('&', '7'),
    ('*', '8'),
    ('(', '9'),
    (')', '0'),
    ('_', '-'),
    ('+', '='),
    ('{', '['),
    ('}', ']'),
    ('|', '\\'),
    (':', ';'),
    ('"', '\''),
    ('<', ','),
    ('>', '.'),
    ('?', '/'),
    ('~', '`'),
];

#[tokio::test]
async fn normal_mode_capital_binding_matches_in_every_reporting_mode() {
    // The default `G` binding (`<S-g>` in keymaps.lua) must fire however the
    // terminal reports the key, and plain `g` must not fire it.
    for (mode, event) in all_modes('G', 'g') {
        let chord = key_event_to_chord(event).unwrap();
        let (_dir, runtime, _rx) = make_runtime().await;
        let resolution = runtime.lua.registries.keymaps.lock().unwrap().resolve(
            "normal",
            None,
            std::slice::from_ref(&chord),
        );
        match resolution {
            KeyResolution::Match(binding) => assert!(
                matches!(binding.action, UiAction::TranscriptCursorTo { last: true }),
                "{mode}: {:?}",
                binding.action
            ),
            other => panic!("{mode}: expected a match, got {other:?}"),
        }
    }
}

#[tokio::test]
async fn normal_mode_swallows_capitals_without_a_binding() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.surface.mode = "normal".into();
    runtime
        .handle_key(KeyEvent::new(KeyCode::Char('Q'), KeyModifiers::SHIFT))
        .await
        .unwrap();
    assert!(runtime.surface.input.text.is_empty());
}

#[test]
fn bindings_that_differ_only_by_case_are_distinct_chords() {
    use crate::keymap::{KeyBindingKey, KeymapRegistry, parse_chord};
    let lower = parse_chord("g").unwrap();
    let upper = parse_chord("G").unwrap();
    assert_ne!(lower, upper);
    assert_eq!(upper, parse_chord("shift-g").unwrap());
    assert_eq!(upper, parse_chord("shift-G").unwrap());

    let mut registry = KeymapRegistry::default();
    for (chord, action) in [(&lower, UiAction::Noop), (&upper, UiAction::Quit)] {
        registry
            .set(
                crate::claims::ClaimOwner::User,
                KeyBindingKey {
                    mode: "normal".into(),
                    context: None,
                    sequence: crate::keymap::KeySequence(vec![chord.clone()]),
                },
                action,
                "test".into(),
                None,
            )
            .unwrap();
    }
    for (mode, event) in all_modes('G', 'g') {
        let chord = key_event_to_chord(event).unwrap();
        match registry.resolve("normal", None, &[chord]) {
            KeyResolution::Match(b) => assert!(matches!(b.action, UiAction::Quit), "{mode}"),
            other => panic!("{mode}: {other:?}"),
        }
    }
    let plain = key_event_to_chord(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::NONE)).unwrap();
    match registry.resolve("normal", None, &[plain]) {
        KeyResolution::Match(b) => assert!(matches!(b.action, UiAction::Noop)),
        other => panic!("{other:?}"),
    }
}

fn screen_rows(terminal: &ratatui::Terminal<TestBackend>) -> Vec<String> {
    let buffer = terminal.backend().buffer();
    (0..buffer.area.height)
        .map(|y| {
            (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
        })
        .collect()
}

#[tokio::test]
async fn typing_and_scrolling_reuse_the_snapshot_and_keep_the_scroll_readout_live() {
    use rb_ipc::TranscriptMessage;
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.snapshot.transcript.messages = (0..120)
        .map(|i| {
            TranscriptMessage::assistant_text(format!(
                "## Part {i}\n\nA paragraph of **text** for part {i}."
            ))
        })
        .collect();
    // Wide enough that the statusline's right group, which ends in the scroll
    // readout, is not clipped.
    let mut terminal = ratatui::Terminal::new(TestBackend::new(200, 24)).unwrap();
    let mut draw = |runtime: &mut TuiRuntime| {
        terminal
            .draw(|frame| runtime.draw(frame).expect("draw ok"))
            .expect("terminal draw ok");
    };
    // A cold history builds in time slices, so a loaded machine needs more
    // frames than a quiet one. The readout is only live once it is built.
    let mut frames = 0;
    loop {
        draw(&mut runtime);
        frames += 1;
        if frames >= 2 && runtime.surface.panel_state["transcript"]["loading"] != true {
            break;
        }
        assert!(frames < 1_000, "the transcript never finished building");
    }
    let generation = runtime.snapshot.generation();
    let count = runtime.snapshot.serialize_count();

    let mut readouts = Vec::new();
    for step in 1..=6u16 {
        runtime.surface.input.text.push('x');
        runtime.surface.input.cursor = step as usize;
        runtime
            .surface
            .scroll_offsets
            .insert("transcript".into(), step * 40);
        draw(&mut runtime);
        readouts.push(runtime.snapshot.scroll_pct);
    }
    assert_eq!(
        runtime.snapshot.serialize_count(),
        count,
        "typing and scrolling must not reserialize"
    );
    assert_eq!(runtime.snapshot.generation(), generation);
    assert!(
        readouts.windows(2).all(|w| w[0] != w[1]),
        "the scroll position must keep moving: {readouts:?}"
    );

    // The statusline reads the position from the shared state table, where
    // the runtime patches it at the start of a frame from the report the
    // panel published in the one before. One more frame and the last
    // position shows.
    draw(&mut runtime);
    assert_eq!(
        runtime.snapshot.serialize_count(),
        count,
        "typing and scrolling must not reserialize"
    );
    let rows = screen_rows(&terminal);
    let status = rows
        .iter()
        .find(|r| r.contains('%'))
        .expect("scroll readout on screen");
    let shown: u32 = status
        .split_whitespace()
        .find_map(|w| {
            w.strip_prefix('\u{2191}')
                .and_then(|w| w.strip_suffix('%'))
                .and_then(|n| n.parse().ok())
        })
        .expect("percent value");
    let want = (readouts.last().unwrap().unwrap() * 100.0).round() as u32;
    assert_eq!(
        shown, want,
        "statusline shows a stale scroll position: {status:?}"
    );
}

#[tokio::test]
async fn markdown_paints_with_theme_colors_in_the_real_transcript() {
    use ratatui::style::Modifier;
    use rb_ipc::TranscriptMessage;
    let (_dir, mut runtime, _rx) = make_runtime().await;
    let style = |group: &str| {
        runtime
            .lua
            .registries
            .themes
            .lock()
            .unwrap()
            .to_ratatui_style(group)
    };
    let (h1_fg, body_fg, inline_bg, block_bg, keyword_fg) = (
        style("markdown.heading.1").fg.expect("h1 fg"),
        style("body").fg.expect("body fg"),
        style("markdown.code.inline").bg.expect("inline code bg"),
        style("markdown.code.block").bg.expect("code block bg"),
        style("syntax.keyword").fg.expect("keyword fg"),
    );
    runtime.snapshot.transcript.messages = vec![TranscriptMessage::assistant_text(
        "# Title\n\nSome **bold** and `code` here.\n\n- one\n- two\n\n```rust\nfn main() {}\n```\n\n| a | b |\n|---|---|\n| 1 | 2 |",
    )];
    let mut terminal = ratatui::Terminal::new(TestBackend::new(60, 30)).unwrap();
    terminal
        .draw(|frame| runtime.draw(frame).expect("draw ok"))
        .expect("terminal draw ok");
    let rows = screen_rows(&terminal);
    let find = |needle: &str| {
        rows.iter()
            .position(|r| r.contains(needle))
            .unwrap_or_else(|| panic!("{needle:?} not on screen:\n{}", rows.join("\n")))
    };
    let cell_at = |row: usize, needle: &str| {
        let x = rows[row].find(needle).unwrap();
        let col = rows[row][..x].chars().count() as u16;
        terminal.backend().buffer()[(col, row as u16)].clone()
    };

    let title = cell_at(find("Title"), "Title");
    assert_eq!(title.fg, h1_fg, "h1 color from the active theme");
    assert!(
        title.modifier.contains(Modifier::BOLD) && title.modifier.contains(Modifier::UNDERLINED)
    );

    let bold = cell_at(find("bold"), "bold");
    assert!(bold.modifier.contains(Modifier::BOLD));
    assert_eq!(
        bold.fg, body_fg,
        "body color survives the stacked bold style"
    );

    let code = cell_at(find("code"), "code");
    assert_eq!(code.bg, inline_bg, "inline code background");

    assert!(rows[find("one")].contains("• one"));

    let kw_row = find("fn main");
    let kw = cell_at(kw_row, "fn");
    assert_eq!(kw.fg, keyword_fg, "keyword color from syntax.keyword");
    assert_eq!(kw.bg, block_bg, "code panel background behind tokens");
    // The panel is a rectangle: the label row above and the code row share
    // the same background run, which reaches past the end of the text.
    let code_bg = block_bg;
    let bg_run = |row: usize| -> (u16, u16) {
        let buffer = terminal.backend().buffer();
        let cols: Vec<u16> = (0..buffer.area.width)
            .filter(|&x| buffer[(x, row as u16)].bg == code_bg)
            .collect();
        (*cols.first().unwrap(), *cols.last().unwrap())
    };
    let label_row = find("rust");
    assert_eq!(
        bg_run(label_row),
        bg_run(kw_row),
        "label and code rows differ in width"
    );
    let (start, end) = bg_run(kw_row);
    assert!(
        end > start + "fn main() {}".len() as u16 + 4,
        "panel is padded past the text"
    );

    assert!(
        rows[find("│ a")].contains("│ b"),
        "table renders with borders"
    );
}

// ---------------------------------------------------------------------------
// Plan card, edits and the editor
// ---------------------------------------------------------------------------

fn plan_item() -> BatchApprovalItem {
    use rb_ipc::{ApprovalChoice, ApprovalChoiceOption};
    let option = |choice, label: &str| ApprovalChoiceOption {
        choice,
        label: label.to_string(),
    };
    BatchApprovalItem {
        tool_use_id: None,
        grants: None,
        cwd: None,
        approval_id: "ap-plan".into(),
        tool_name: "exit_plan".into(),
        args: serde_json::json!({ "plan": "1. Add the flag." }),
        reason: "the plan needs your approval".into(),
        mode: "plan".into(),
        matched_rules: vec![],
        has_preview: false,
        preview: None,
        choices: vec![
            option(ApprovalChoice::PlanRegular, "regular"),
            option(ApprovalChoice::PlanAuto, "auto"),
            option(ApprovalChoice::PlanFresh, "fresh"),
            option(ApprovalChoice::PlanKeep, "keep"),
        ],
        editable: Some("plan".into()),
        served: false,
        auto_review: None,
    }
}

#[tokio::test]
async fn stale_agent_observe_never_switches_or_claims_ownership() {
    let (_dir, mut runtime, log) = make_runtime_logging().await;
    runtime.surface.input.text = "retained parent draft".into();
    runtime.surface.input.cursor = 7;
    for status in [Some("completed"), Some("failed"), Some("cancelled"), None] {
        runtime.snapshot.runs.by_id.clear();
        if let Some(status) = status {
            runtime
                .snapshot
                .runs
                .by_id
                .insert("child".into(), serde_json::json!({"status": status}));
        }
        runtime
            .apply_command_result(CommandResult::UiAction("agent.observe.child".into()))
            .await
            .unwrap();
        assert_eq!(runtime.snapshot.session_id.as_deref(), Some("s-1"));
        assert_eq!(runtime.surface.input.text, "retained parent draft");
        assert_eq!(runtime.surface.input.cursor, 7);
        assert!(runtime.snapshot.observation.is_none());
        assert!(last_notice(&runtime).contains("no longer running"));
        assert!(
            sent(&log).await.is_empty(),
            "no watch/attach/resume/switch requests"
        );
    }
}

#[tokio::test]
async fn agent_observe_switches_to_the_childs_session_and_leaves_the_parents_turn_alone() {
    check_child_view(true).await;
}

#[tokio::test]
async fn agent_open_switches_to_the_childs_session_and_leaves_the_parents_turn_alone() {
    check_child_view(false).await;
}

/// The view recurses: from a child's view its own children open the same
/// way. The bound `agent.back` goes up one level and Esc returns to main.
/// Every binding runs in a child's view as in the main one.
#[tokio::test]
async fn views_go_down_the_tree_and_back_up_a_level_at_a_time() {
    let (_dir, mut runtime, log) = make_runtime_logging().await;
    let cfg_dir = tempfile::tempdir().unwrap();
    let cfg = cfg_dir.path().join("test.lua");
    std::fs::write(
        &cfg,
        r#"
        rb.ui.keymap.set('insert', '<C-x><Up>', 'agent.back')
        rb.ui.action.register('test.ran', function() _G.ran = true end)
        rb.ui.keymap.set('insert', '<F1>', 'test.ran')
        rb.ui.keymap.set('insert', '<F2>', 'input.clear')
    "#,
    )
    .unwrap();
    runtime.lua.run_test_file(&cfg).unwrap();
    runtime.surface.mode = "insert".into();
    runtime.surface.input.text = "parent draft".into();
    runtime.surface.input.cursor = 3;
    runtime
        .handle_server_event(ServerEvent::RunList {
            runs: vec![
                child_run("mid", rb_ipc::AgentRunStatus::Running, 0),
                child_run("deep", rb_ipc::AgentRunStatus::Running, 1),
            ],
        })
        .await
        .unwrap();
    let viewed = |runtime: &TuiRuntime| {
        runtime
            .snapshot
            .observation
            .as_ref()
            .map(|o| o.child_session_id.clone())
    };
    runtime
        .apply_command_result(CommandResult::UiAction("agent.open.mid".into()))
        .await
        .unwrap();
    runtime
        .apply_command_result(CommandResult::UiAction("agent.open.deep".into()))
        .await
        .unwrap();
    assert_eq!(viewed(&runtime).as_deref(), Some("deep"));

    // Every binding runs here: a Lua action, an input action on this draft.
    type_on_card(&mut runtime, "abc").await;
    runtime
        .handle_key(make_key(KeyCode::F(1), KeyModifiers::NONE))
        .await
        .unwrap();
    assert_eq!(
        runtime.lua.eval_json("return _G.ran == true").unwrap(),
        serde_json::json!(true)
    );
    runtime
        .handle_key(make_key(KeyCode::F(2), KeyModifiers::NONE))
        .await
        .unwrap();
    assert!(runtime.surface.input.text.is_empty());

    // A bound back action visits the immediate parent.
    runtime
        .handle_key(make_key(KeyCode::Char('x'), KeyModifiers::CONTROL))
        .await
        .unwrap();
    runtime
        .handle_key(make_key(KeyCode::Up, KeyModifiers::NONE))
        .await
        .unwrap();
    assert_eq!(viewed(&runtime).as_deref(), Some("mid"));
    runtime
        .handle_key(make_key(KeyCode::Esc, KeyModifiers::NONE))
        .await
        .unwrap();
    assert_eq!(viewed(&runtime), None);
    assert_eq!(runtime.surface.input.text, "parent draft");
    assert_eq!(runtime.surface.input.cursor, 3);
    let requests = sent(&log).await;
    assert!(
        requests.iter().all(|r| matches!(
            r,
            ClientRequest::WatchChild { .. } | ClientRequest::UnwatchChild { .. }
        )),
        "{requests:?}"
    );
    assert_eq!(requests.len(), 6, "{requests:?}");
}

/// A child's view is the child's session on screen: its transcript fills
/// the view, what is typed is the child's draft and goes to it, and the
/// parent's draft waits apart. Enter steers the child's turn and Ctrl-C
/// interrupts it, as on the main session; Esc returns to the parent.
/// Nothing touches the parent's turn, which runs on behind the view.
async fn check_child_view(observe_only: bool) {
    use rb_ipc::TranscriptMessage;
    let (_dir, mut runtime, log) = make_runtime_logging().await;
    runtime.surface.mode = "insert".into();
    runtime.surface.input.text = "retained parent draft".into();
    runtime.surface.input.cursor = 7;
    simulate_turn_in_progress(&mut runtime);
    runtime.snapshot.runs.by_id.insert(
        "child".into(),
        serde_json::json!({"status":"running","alias":"scout"}),
    );
    let open = if observe_only {
        "agent.observe.child"
    } else {
        "agent.open.child"
    };
    runtime
        .apply_command_result(CommandResult::UiAction(open.into()))
        .await
        .unwrap();
    let observation = runtime
        .snapshot
        .observation
        .as_ref()
        .expect("the child's view")
        .clone();
    assert_eq!(runtime.snapshot.session_id.as_deref(), Some("s-1"));
    let state = runtime.snapshot.to_json().unwrap();
    assert_eq!(state["observation"]["alias"], "scout");
    let scoped = |initial, events, ended| ServerEvent::ChildObservation {
        observer_id: observation.observer_id.clone(),
        parent_session_id: "s-1".into(),
        child_session_id: "child".into(),
        snapshot: initial,
        events,
        ended,
        earlier: 0,
    };
    runtime
        .handle_server_event(scoped(
            true,
            vec![
                ServerEvent::MessageAdded {
                    message: TranscriptMessage::user_text("child task"),
                },
                ServerEvent::AssistantMessageStart,
                ServerEvent::AssistantTextDelta {
                    text: "child live tail".into(),
                },
            ],
            false,
        ))
        .await
        .unwrap();
    runtime
        .handle_server_event(ServerEvent::MessageAdded {
            message: TranscriptMessage::user_text("parent updated while watching"),
        })
        .await
        .unwrap();
    runtime.handle_paste("pasted ").await.unwrap();
    type_on_card(&mut runtime, "words").await;
    assert_eq!(runtime.surface.input.text, "pasted words");
    assert_eq!(
        runtime.surface.parent_draft.as_ref().unwrap().text,
        "retained parent draft"
    );
    runtime
        .handle_key(make_key(KeyCode::Enter, KeyModifiers::NONE))
        .await
        .unwrap();
    assert!(runtime.surface.input.text.is_empty());

    let parent_messages = runtime.snapshot.transcript.messages.clone();
    let mut terminal = ratatui::Terminal::new(TestBackend::new(120, 36)).unwrap();
    terminal.draw(|frame| runtime.draw(frame).unwrap()).unwrap();
    let rendered = screen_rows(&terminal).join("\n");
    assert!(rendered.contains("child live tail"), "{rendered}");
    assert!(rendered.contains("scout"), "the child is named: {rendered}");
    assert!(
        !rendered.contains("parent updated while watching"),
        "{rendered}"
    );
    assert!(!rendered.contains("read-only"), "{rendered}");

    // Ctrl-C with an empty box interrupts the child's turn, not the
    // parent's, and the view stays.
    runtime
        .handle_key(make_key(KeyCode::Char('c'), KeyModifiers::CONTROL))
        .await
        .unwrap();
    assert!(runtime.snapshot.observation.is_some());
    // Esc returns to the parent, from normal mode too, and interrupts nothing.
    runtime.surface.mode = "normal".into();
    runtime
        .handle_key(make_key(KeyCode::Esc, KeyModifiers::NONE))
        .await
        .unwrap();
    assert!(runtime.snapshot.observation.is_none());
    assert_eq!(runtime.surface.input.text, "retained parent draft");
    assert_eq!(runtime.surface.input.cursor, 7);
    assert!(runtime.is_agent_running(), "the parent's turn still runs");
    runtime
        .handle_server_event(scoped(
            false,
            vec![ServerEvent::AssistantTextDelta {
                text: "STALE".into(),
            }],
            false,
        ))
        .await
        .unwrap();
    assert!(runtime.snapshot.transcript.streaming.text.is_empty());
    assert_eq!(runtime.snapshot.transcript.messages, parent_messages);
    let requests = sent(&log).await;
    assert!(
        matches!(
            requests.as_slice(),
            [
                ClientRequest::WatchChild { child_session_id, .. },
                ClientRequest::SubmitInput { session_id: to, content, delivery: Delivery::Steer, .. },
                ClientRequest::CancelTurn { session_id: cancelled },
                ClientRequest::UnwatchChild { .. },
            ] if child_session_id == "child"
                && to == "child"
                && content == "pasted words"
                && cancelled == "child"
        ),
        "the child gets the message and the interrupt: {requests:?}"
    );
}

async fn runtime_with_plan_card() -> (
    tempfile::TempDir,
    TuiRuntime,
    tokio::sync::oneshot::Receiver<ClientRequest>,
) {
    let (dir, mut runtime, rx) = make_runtime().await;
    runtime.surface.mode = "insert".into();
    runtime
        .handle_server_event(ServerEvent::BatchApprovalRequested {
            session_id: "s-1".into(),
            items: vec![plan_item()],
            held_allow: vec![],
        })
        .await
        .unwrap();
    assert_eq!(runtime.surface.mode, "approval");
    // As if the card had been up a while.
    runtime.surface.approval_quiet = Default::default();
    paint_card(&mut runtime);
    (dir, runtime, rx)
}

/// Regression: an approval card that came up while the user typed a steer
/// took the typed letters as answers, so the `y` of "yes" approved the call.
#[tokio::test]
async fn keys_typed_as_an_approval_card_comes_up_answer_nothing() {
    let (_dir, mut runtime, mut rx) = make_runtime().await;
    runtime.surface.mode = "insert".into();
    runtime
        .handle_server_event(ServerEvent::BatchApprovalRequested {
            session_id: "s-1".into(),
            items: vec![shell_item("ap-plan")],
            held_allow: vec![],
        })
        .await
        .unwrap();
    assert_eq!(runtime.surface.mode, "approval");
    for c in "yes and 1".chars() {
        runtime
            .handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE))
            .await
            .unwrap();
    }
    assert!(rx.try_recv().is_err(), "nothing was answered");
    assert_eq!(runtime.surface.mode, "approval");
    // Once the keyboard rested, a key answers the painted card.
    runtime.surface.approval_quiet = Default::default();
    paint_card(&mut runtime);
    runtime
        .handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE))
        .await
        .unwrap();
    assert!(decision_sent(rx).await.approved);
}

async fn decision_sent(
    rx: tokio::sync::oneshot::Receiver<ClientRequest>,
) -> rb_ipc::ApprovalDecision {
    let request = tokio::time::timeout(Duration::from_millis(500), rx)
        .await
        .expect("a response was sent")
        .expect("request capture");
    match request {
        ClientRequest::BatchApprovalResponse { mut decisions, .. } => decisions
            .remove("ap-plan")
            .expect("a decision for the plan"),
        other => panic!("expected BatchApprovalResponse, got {other:?}"),
    }
}

#[tokio::test]
async fn each_numbered_choice_of_a_plan_card_is_sent_as_that_choice() {
    use rb_ipc::ApprovalChoice;
    for (index, expected) in [
        (0, ApprovalChoice::PlanRegular),
        (1, ApprovalChoice::PlanAuto),
        (2, ApprovalChoice::PlanFresh),
    ] {
        let (_dir, mut runtime, rx) = runtime_with_plan_card().await;

        runtime
            .dispatch_action(UiAction::ApprovalChoose { index })
            .await
            .unwrap();

        let decision = decision_sent(rx).await;
        assert!(decision.approved);
        assert_eq!(decision.choice, Some(expected));
        assert_eq!(decision.reason, None);
        assert!(runtime.snapshot.approval.batch.is_empty());
        assert_eq!(runtime.surface.mode, "insert", "the card is gone");
    }
}

#[tokio::test]
async fn y_on_a_plan_card_takes_the_first_choice_and_session_keys_do_nothing() {
    use rb_ipc::ApprovalChoice;
    let (_dir, mut runtime, rx) = runtime_with_plan_card().await;

    paint_card(&mut runtime);
    runtime
        .dispatch_action(UiAction::ApprovalRespondSession)
        .await
        .unwrap();
    runtime
        .dispatch_action(UiAction::ApprovalRespondProject)
        .await
        .unwrap();
    assert_eq!(runtime.snapshot.approval.batch.len(), 1, "still waiting");

    runtime
        .dispatch_action(UiAction::ApprovalRespond { approved: true })
        .await
        .unwrap();
    assert_eq!(
        decision_sent(rx).await.choice,
        Some(ApprovalChoice::PlanRegular)
    );
}

#[tokio::test]
async fn keeping_the_plan_asks_for_feedback_and_sends_it_on_enter() {
    use rb_ipc::ApprovalChoice;
    let (_dir, mut runtime, rx) = runtime_with_plan_card().await;

    runtime
        .dispatch_action(UiAction::ApprovalChoose { index: 3 })
        .await
        .unwrap();
    assert_eq!(runtime.surface.approval_feedback.as_deref(), Some(""));
    assert_eq!(runtime.snapshot.approval.batch.len(), 1, "nothing sent yet");

    for c in "split it".chars() {
        runtime
            .handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE))
            .await
            .unwrap();
    }
    runtime
        .handle_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE))
        .await
        .unwrap();
    runtime
        .handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
        .await
        .unwrap();

    let decision = decision_sent(rx).await;
    assert!(decision.approved);
    assert_eq!(decision.choice, Some(ApprovalChoice::PlanKeep));
    assert_eq!(decision.reason.as_deref(), Some("split i"));
    assert_eq!(runtime.surface.approval_feedback, None);
}

#[tokio::test]
async fn escape_takes_the_feedback_back_to_the_card() {
    let (_dir, mut runtime, _rx) = runtime_with_plan_card().await;
    runtime
        .dispatch_action(UiAction::ApprovalChoose { index: 3 })
        .await
        .unwrap();

    runtime
        .handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
        .await
        .unwrap();

    assert_eq!(runtime.surface.approval_feedback, None);
    assert_eq!(runtime.snapshot.approval.batch.len(), 1);
    assert_eq!(runtime.surface.mode, "approval");
}

#[tokio::test]
async fn pasted_text_goes_into_the_feedback() {
    let (_dir, mut runtime, _rx) = runtime_with_plan_card().await;
    runtime
        .dispatch_action(UiAction::ApprovalChoose { index: 3 })
        .await
        .unwrap();

    runtime.handle_paste("line one\nline two").await.unwrap();

    assert_eq!(
        runtime.surface.approval_feedback.as_deref(),
        Some("line one\nline two")
    );
}

#[tokio::test]
async fn an_edited_plan_goes_back_with_the_choice() {
    let (_dir, mut runtime, rx) = runtime_with_plan_card().await;
    runtime
        .dispatch_action(UiAction::ApprovalEdit)
        .await
        .unwrap();
    assert_eq!(
        runtime.pending_editor,
        Some(editor::EditorJob::ApprovalInput),
        "the loop is asked to run the editor"
    );

    // The editor returned a rewritten plan.
    runtime.finish_editor(
        editor::EditorJob::ApprovalInput,
        Ok(Some("1. Only this.".to_string())),
    );
    assert!(runtime.snapshot.approval.batch[0].edited);
    assert_eq!(
        runtime.snapshot.approval.batch[0].args["plan"],
        "1. Only this."
    );

    runtime
        .dispatch_action(UiAction::ApprovalChoose { index: 0 })
        .await
        .unwrap();

    let decision = decision_sent(rx).await;
    assert_eq!(
        decision.input,
        Some(serde_json::json!({ "plan": "1. Only this." }))
    );
}

#[tokio::test]
async fn an_edited_shell_command_is_sent_with_the_approval_and_not_with_a_denial() {
    for approved in [true, false] {
        let (_dir, mut runtime, rx) = make_runtime().await;
        runtime.surface.mode = "insert".into();
        runtime
            .handle_server_event(ServerEvent::BatchApprovalRequested {
                session_id: "s-1".into(),
                items: vec![BatchApprovalItem {
                    tool_use_id: None,
                    grants: Some(rb_schema::approval::ApprovalGrants {
                        tool: Some(rb_schema::approval::ApprovalToolGrant::ExactCommand {
                            tool: "shell".into(),
                            command: "rm -r build".into(),
                        }),
                        directories: vec![],
                        standing_scopes: vec![
                            rb_schema::approval::ApprovalScope::Session,
                            rb_schema::approval::ApprovalScope::Project,
                        ],
                    }),
                    cwd: None,
                    approval_id: "ap-plan".into(),
                    tool_name: "shell".into(),
                    args: serde_json::json!({ "command": "rm -r build" }),
                    reason: "needs approval".into(),
                    mode: "regular".into(),
                    matched_rules: vec![],
                    has_preview: false,
                    preview: None,
                    choices: Vec::new(),
                    editable: Some("command".into()),
                    served: false,
                    auto_review: None,
                }],
                held_allow: vec![],
            })
            .await
            .unwrap();
        runtime.finish_editor(
            editor::EditorJob::ApprovalInput,
            Ok(Some("ls build".to_string())),
        );
        assert!(runtime.snapshot.approval.batch[0].grants.is_none());

        paint_card(&mut runtime);
        runtime
            .dispatch_action(UiAction::ApprovalRespond { approved })
            .await
            .unwrap();

        let decision = decision_sent(rx).await;
        assert_eq!(decision.approved, approved);
        if approved {
            assert_eq!(
                decision.input,
                Some(serde_json::json!({ "command": "ls build" }))
            );
        } else {
            assert_eq!(decision.input, None);
        }
    }
}

#[tokio::test]
async fn an_editor_that_changed_nothing_or_failed_leaves_the_card_as_it_was() {
    let (_dir, mut runtime, _rx) = runtime_with_plan_card().await;

    runtime.finish_editor(
        editor::EditorJob::ApprovalInput,
        Ok(Some("1. Add the flag.".to_string())),
    );
    assert!(!runtime.snapshot.approval.batch[0].edited);

    runtime.finish_editor(editor::EditorJob::ApprovalInput, Ok(None));
    assert!(!runtime.snapshot.approval.batch[0].edited);

    runtime.finish_editor(
        editor::EditorJob::ApprovalInput,
        Err(std::io::Error::other("no such editor")),
    );
    assert!(!runtime.snapshot.approval.batch[0].edited);
    assert!(runtime.snapshot.daemon.status.contains("no such editor"));
}

#[tokio::test]
async fn the_input_box_is_edited_in_the_editor_and_the_cursor_goes_to_the_end() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.surface.mode = "insert".into();
    runtime.surface.input.text = "draft".into();

    runtime.dispatch_action(UiAction::EditInput).await.unwrap();
    assert_eq!(runtime.pending_editor, Some(editor::EditorJob::Input));
    runtime.finish_editor(
        editor::EditorJob::Input,
        Ok(Some("a longer message\nover two lines".to_string())),
    );

    assert_eq!(
        runtime.surface.input.text,
        "a longer message\nover two lines"
    );
    assert_eq!(
        runtime.surface.input.cursor,
        runtime.surface.input.text.len()
    );
}

#[tokio::test]
async fn a_file_edit_effect_becomes_an_editor_job_for_that_path() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    let path = std::path::PathBuf::from("/nowhere/init.lua");
    runtime
        .lua
        .registries
        .effects
        .push(crate::lua::UiEffect::EditFile(path.clone()));
    runtime.sync_effects();
    assert_eq!(runtime.pending_editor, Some(editor::EditorJob::File(path)));
}

#[tokio::test]
async fn editing_the_config_init_lua_suggests_a_reload_and_nothing_else_does() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    let cfg = tempfile::tempdir().unwrap();
    runtime.config_dir = cfg.path().to_path_buf();

    runtime.config_file_edited(&cfg.path().join("unrelated.lua"));
    assert!(msg_texts(&runtime).is_empty(), "another file");

    runtime.config_file_edited(&cfg.path().join("init.lua"));
    let msgs = msg_texts(&runtime);
    assert_eq!(msgs.len(), 1, "{msgs:?}");
    assert!(msgs[0].contains("/reload for sessions"), "{msgs:?}");
    assert!(msgs[0].contains("/restart for the UI"), "{msgs:?}");
    assert!(runtime.snapshot.transcript.messages.is_empty());
}

#[tokio::test]
async fn ctrl_g_opens_the_editor_in_insert_mode_and_on_an_approval_card() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.surface.mode = "insert".into();
    runtime
        .handle_key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL))
        .await
        .unwrap();
    assert_eq!(runtime.pending_editor, Some(editor::EditorJob::Input));

    let (_dir, mut runtime, _rx) = runtime_with_plan_card().await;
    runtime
        .handle_key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL))
        .await
        .unwrap();
    assert_eq!(
        runtime.pending_editor,
        Some(editor::EditorJob::ApprovalInput)
    );
}

#[tokio::test]
async fn digits_choose_on_a_plan_card() {
    use rb_ipc::ApprovalChoice;
    let (_dir, mut runtime, rx) = runtime_with_plan_card().await;

    runtime
        .handle_key(KeyEvent::new(KeyCode::Char('3'), KeyModifiers::NONE))
        .await
        .unwrap();

    assert_eq!(
        decision_sent(rx).await.choice,
        Some(ApprovalChoice::PlanFresh)
    );
}

/// The planning turn ended, so its last events (`TurnReady`) reach the client
/// after the handoff and before the new session opens. They must not pass
/// for the new session opening: the plan goes to the new session, which the
/// client then owns, and not to the one it just left.
#[tokio::test]
async fn a_plan_handoff_opens_the_new_session_and_sends_the_plan_to_it() {
    let (link, mut daemon) = memory_link(TEST_BUILD);
    let mut runtime = make_runtime_with_client(link);
    runtime.surface.mode = "insert".into();
    runtime.surface.turns.awaiting_plan_handoff = Some("s-1".into());

    let daemon_side = tokio::spawn(async move {
        let mut seen = Vec::new();
        while let Some((id, request)) = next_request(&mut daemon).await {
            if let ClientRequest::OpenSession { resume, .. } = &request {
                assert_eq!(resume.as_deref(), Some("s-2"));
                // The old session's last event comes first.
                daemon.push(ServerEvent::TurnReady {
                    session_id: "s-1".into(),
                });
                daemon.reply(
                    id,
                    vec![ServerEvent::SessionOpened {
                        earlier: 0,
                        session_id: "s-2".into(),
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
            }
            let is_send = matches!(request, ClientRequest::SubmitInput { .. });
            seen.push(request);
            if is_send {
                break;
            }
        }
        seen
    });

    runtime
        .handle_server_event(ServerEvent::PlanHandoff {
            source_session_id: "s-1".into(),
            session_id: "s-2".into(),
            prompt: "Carry out the plan.".into(),
        })
        .await
        .unwrap();

    let seen = tokio::time::timeout(Duration::from_secs(2), daemon_side)
        .await
        .expect("the plan was sent")
        .unwrap();
    assert_eq!(runtime.snapshot.session_id.as_deref(), Some("s-2"));
    let Some(ClientRequest::SubmitInput {
        session_id,
        content,
        ..
    }) = seen.last()
    else {
        panic!("the last request is the plan: {seen:?}");
    };
    assert_eq!(session_id, "s-2");
    assert_eq!(content, "Carry out the plan.");
    assert!(
        seen.iter().any(
            |r| matches!(r, ClientRequest::DetachSession { session_id } if session_id == "s-1")
        ),
        "the planning session is left: {seen:?}"
    );
}

/// An observer of another session does not follow a plan it did not make.
#[tokio::test]
async fn a_plan_handoff_of_another_session_is_ignored() {
    let (_dir, mut runtime, rx) = make_runtime().await;
    runtime
        .handle_server_event(ServerEvent::PlanHandoff {
            source_session_id: "elsewhere".into(),
            session_id: "s-2".into(),
            prompt: "Carry out the plan.".into(),
        })
        .await
        .unwrap();
    assert!(nothing_sent(rx).await);
    assert_eq!(runtime.snapshot.session_id.as_deref(), Some("s-1"));
}

/// What the daemon says of a session this client alone holds, with nothing
/// running for it: leaving it ends it, and nothing is lost.
pub(super) fn lone_idle_status(session_id: &str) -> ServerEvent {
    session_status(session_id, 1, false, rb_ipc::SessionWork::default())
}

/// A live session's status: who holds it and what runs for it.
pub(super) fn session_status(
    session_id: &str,
    clients: u32,
    turn: bool,
    work: rb_ipc::SessionWork,
) -> ServerEvent {
    ServerEvent::SessionStatus {
        session_id: session_id.to_string(),
        live: true,
        held: clients > 0,
        busy: turn || !work.is_idle(),
        clients,
        turn,
        work,
    }
}

/// The next request past the status a client asks before it leaves its
/// session, which this answers: the client alone holds it, and nothing runs.
pub(super) async fn next_request(daemon: &mut MemoryDaemon) -> Option<(u64, ClientRequest)> {
    loop {
        let (id, request) = daemon.next_request().await?;
        if let ClientRequest::GetSessionStatus { session_id } = &request {
            daemon.reply(id, vec![lone_idle_status(session_id)]);
            continue;
        }
        return Some((id, request));
    }
}

/// A daemon that refuses `OpenSession` with an `Error` and nothing else.
/// Returns the requests it saw.
pub(super) fn refusing_daemon(
    mut daemon: rb_client::link::MemoryDaemon,
) -> tokio::task::JoinHandle<Vec<ClientRequest>> {
    tokio::spawn(async move {
        let mut seen = Vec::new();
        while let Some((id, request)) = next_request(&mut daemon).await {
            if matches!(request, ClientRequest::OpenSession { .. }) {
                daemon.reply(
                    id,
                    vec![ServerEvent::Error {
                        message: "cannot open session".into(),
                        code: None,
                    }],
                );
            }
            seen.push(request);
        }
        seen
    })
}

/// The daemon cannot open the session the user picked: the log is gone or
/// corrupt. The client has to come back to its loop with the old session
/// still shown, and not wait for a `SessionOpened` that never comes.
#[tokio::test]
async fn a_refused_resume_returns_and_keeps_the_session_shown() {
    let (link, daemon) = memory_link(TEST_BUILD);
    let mut runtime = make_runtime_with_client(link);
    runtime.surface.input.text = "draft".into();
    let daemon_side = refusing_daemon(daemon);

    let control = tokio::time::timeout(
        Duration::from_secs(2),
        runtime.resume_session("s-gone".into()),
    )
    .await
    .expect("the refusal ends the wait")
    .unwrap();

    assert!(matches!(control, LoopControl::Continue));
    assert_eq!(runtime.snapshot.session_id.as_deref(), Some("s-1"));
    assert_eq!(runtime.surface.input.text, "draft", "the input is kept");
    let last = runtime.snapshot.transcript.messages.last().unwrap();
    assert!(
        format!("{last:?}").contains("cannot open session"),
        "the refusal is in the transcript"
    );
    drop(runtime);
    let seen = daemon_side.await.unwrap();
    assert!(
        !seen
            .iter()
            .any(|r| matches!(r, ClientRequest::DetachSession { .. })),
        "the session shown is not left: {seen:?}"
    );
}

/// The plan goes to the session the client opened. When that session does
/// not open, the old one must not get it.
#[tokio::test]
async fn a_plan_handoff_that_does_not_open_sends_no_plan() {
    let (link, daemon) = memory_link(TEST_BUILD);
    let mut runtime = make_runtime_with_client(link);
    runtime.surface.mode = "insert".into();
    runtime.surface.turns.awaiting_plan_handoff = Some("s-1".into());
    let daemon_side = refusing_daemon(daemon);

    tokio::time::timeout(
        Duration::from_secs(2),
        runtime.handle_server_event(ServerEvent::PlanHandoff {
            source_session_id: "s-1".into(),
            session_id: "s-2".into(),
            prompt: "Carry out the plan.".into(),
        }),
    )
    .await
    .expect("the refusal ends the wait")
    .unwrap();

    assert_eq!(runtime.snapshot.session_id.as_deref(), Some("s-1"));
    drop(runtime);
    let seen = daemon_side.await.unwrap();
    assert!(
        !seen
            .iter()
            .any(|r| matches!(r, ClientRequest::SubmitInput { .. })),
        "no message goes to a session that did not open: {seen:?}"
    );
}

/// Several clients can be attached to the planning session. The handoff
/// reaches all of them and only the one that answered the card follows it.
#[tokio::test]
async fn a_client_that_did_not_answer_the_plan_does_not_follow_the_handoff() {
    let (link, mut daemon) = memory_link(TEST_BUILD);
    let mut runtime = make_runtime_with_client(link);
    runtime.surface.mode = "insert".into();

    runtime
        .handle_server_event(ServerEvent::PlanHandoff {
            source_session_id: "s-1".into(),
            session_id: "s-2".into(),
            prompt: "Carry out the plan.".into(),
        })
        .await
        .unwrap();

    assert_eq!(runtime.snapshot.session_id.as_deref(), Some("s-1"));
    let last = runtime.snapshot.transcript.messages.last().unwrap();
    assert!(
        format!("{last:?}").contains("plan approved"),
        "the transcript still says why the turn stopped"
    );
    drop(runtime);
    assert!(daemon.next_request().await.is_none(), "nothing was sent");
}

/// Answering a plan card with the fresh-session choice is what makes this
/// client the one that follows the handoff, and a turn that ends without one
/// clears it.
#[tokio::test]
async fn answering_with_the_fresh_choice_arms_the_handoff_until_the_turn_ends() {
    let (_dir, mut runtime, rx) = runtime_with_plan_card().await;
    runtime
        .handle_key(KeyEvent::new(KeyCode::Char('3'), KeyModifiers::NONE))
        .await
        .unwrap();
    let _ = decision_sent(rx).await;
    assert_eq!(
        runtime.surface.turns.awaiting_plan_handoff.as_deref(),
        Some("s-1")
    );

    runtime
        .handle_server_event(ServerEvent::TurnReady {
            session_id: "s-1".into(),
        })
        .await
        .unwrap();
    assert_eq!(runtime.surface.turns.awaiting_plan_handoff, None);

    // Another choice never arms it.
    let (_dir, mut runtime, rx) = runtime_with_plan_card().await;
    runtime
        .handle_key(KeyEvent::new(KeyCode::Char('1'), KeyModifiers::NONE))
        .await
        .unwrap();
    let _ = decision_sent(rx).await;
    assert_eq!(runtime.surface.turns.awaiting_plan_handoff, None);
}

/// A daemon that opens whatever session it is asked for and takes the
/// detach of the old one.
fn opens_any_session(mut daemon: MemoryDaemon, opened: &'static str) {
    tokio::spawn(async move {
        while let Some((id, request)) = next_request(&mut daemon).await {
            if matches!(request, ClientRequest::OpenSession { .. }) {
                daemon.reply(
                    id,
                    vec![ServerEvent::SessionOpened {
                        earlier: 0,
                        session_id: opened.into(),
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
            }
        }
    });
}

/// A daemon that opens the session asked for and reports the provider and
/// model that request named.
fn opens_session_reporting_model(
    mut daemon: MemoryDaemon,
) -> tokio::sync::oneshot::Receiver<(String, String)> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let mut tx = Some(tx);
        while let Some((id, request)) = next_request(&mut daemon).await {
            if let ClientRequest::OpenSession {
                provider, model, ..
            } = request
            {
                if let Some(tx) = tx.take() {
                    let _ = tx.send((provider, model));
                }
                daemon.reply(
                    id,
                    vec![ServerEvent::SessionOpened {
                        earlier: 0,
                        session_id: "s-2".into(),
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
            }
        }
    });
    rx
}

/// `/new` starts the session on the model the old one runs on, not on a
/// default of the client's.
#[tokio::test]
async fn a_new_session_keeps_the_model_in_use() {
    let (link, daemon) = memory_link(TEST_BUILD);
    let asked = opens_session_reporting_model(daemon);
    let mut runtime = make_runtime_with_client(link);
    runtime.snapshot.provider.current = Some("zai".into());
    runtime.snapshot.model.current = Some("glm-5".into());

    runtime.open_new_session().await.unwrap();

    assert_eq!(
        asked.await.unwrap(),
        ("zai".to_string(), "glm-5".to_string())
    );
    assert_eq!(runtime.snapshot.session_id.as_deref(), Some("s-2"));
}

/// With no model known there is nothing to keep. The client says so and
/// opens nothing, instead of guessing a provider.
#[tokio::test]
async fn a_new_session_without_a_known_model_opens_nothing() {
    let (link, daemon) = memory_link(TEST_BUILD);
    let asked = opens_session_reporting_model(daemon);
    let mut runtime = make_runtime_with_client(link);
    runtime.snapshot.provider.current = None;
    runtime.snapshot.model.current = None;
    runtime.snapshot.session_id = Some("s-1".into());

    runtime.open_new_session().await.unwrap();

    assert_eq!(runtime.snapshot.session_id.as_deref(), Some("s-1"));
    assert!(last_notice(&runtime).contains("No model is selected"));
    drop(runtime);
    assert!(asked.await.is_err(), "no OpenSession was sent");
}

/// `/new` is never held behind a turn.
#[tokio::test]
async fn new_runs_at_once_during_a_turn() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.snapshot.transcript.streaming.text = "working".into();
    assert!(runtime.runs_during_turn("/new"));
    assert!(runtime.runs_during_turn("/clear"));
}

/// The model a session runs on, as the client learns it from the daemon.
pub(super) fn knows_a_model(runtime: &mut TuiRuntime) {
    runtime.snapshot.provider.current = Some("anthropic".into());
    runtime.snapshot.model.current = Some("claude-sonnet-4-5".into());
}

fn queue(runtime: &mut TuiRuntime, texts: &[&str]) {
    for text in texts {
        runtime.surface.deferred_commands.push((*text).into());
    }
}

pub(super) fn last_notice(runtime: &TuiRuntime) -> String {
    runtime
        .snapshot
        .transcript
        .messages
        .last()
        .map(|m| {
            m.content
                .iter()
                .filter_map(|block| match block {
                    rb_schema::transcript::ContentBlock::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<String>()
        })
        .unwrap_or_default()
}

/// A command typed behind a turn of session A belongs to A. Switching to B
/// must not run it in B when B's next turn ends. The messages the daemon
/// queued for A stay with A.
#[tokio::test]
async fn queued_commands_do_not_follow_a_switch_to_another_session() {
    let (link, daemon) = memory_link(TEST_BUILD);
    opens_any_session(daemon, "s-2");
    let mut runtime = make_runtime_with_client(link);
    queue(&mut runtime, &["/compact keep the notes", "/new"]);

    runtime.resume_session("s-2".into()).await.unwrap();

    assert_eq!(runtime.snapshot.session_id.as_deref(), Some("s-2"));
    assert!(runtime.surface.deferred_commands.is_empty());
    assert_eq!(runtime.surface.input.text, "/compact keep the notes\n/new");
    assert_eq!(
        runtime.surface.input.cursor,
        runtime.surface.input.text.len()
    );
    assert!(
        last_notice(&runtime).contains("2 queued commands were not run"),
        "{}",
        last_notice(&runtime)
    );
}

#[tokio::test]
async fn queued_commands_do_not_follow_a_new_session() {
    let (link, daemon) = memory_link(TEST_BUILD);
    opens_any_session(daemon, "s-2");
    let mut runtime = make_runtime_with_client(link);
    knows_a_model(&mut runtime);
    queue(&mut runtime, &["/compact"]);

    runtime.open_new_session().await.unwrap();

    assert!(runtime.surface.deferred_commands.is_empty());
    assert_eq!(runtime.surface.input.text, "/compact");
    assert!(last_notice(&runtime).contains("1 queued command was not run"));
}

/// Resuming the session on screen switches nothing: its queue stays.
#[tokio::test]
async fn resuming_the_open_session_keeps_its_queue() {
    let (link, daemon) = memory_link(TEST_BUILD);
    opens_any_session(daemon, "s-1");
    let mut runtime = make_runtime_with_client(link);
    queue(&mut runtime, &["/compact"]);

    runtime.resume_session("s-1".into()).await.unwrap();

    assert_eq!(runtime.surface.deferred_commands.len(), 1);
    assert!(runtime.surface.input.text.is_empty());
}

// -----------------------------------------------------------------------
// The UI follows the plugins of the session on show (architecture 7.2)
// -----------------------------------------------------------------------

/// A plugin a session was opened with, whose UI half registers `panel`.
/// With the directory that holds its files, which goes when the test does.
fn session_ui_plugin(panel: &str) -> (rb_schema::plugin::PluginInfo, tempfile::TempDir) {
    let guard = tempfile::tempdir().unwrap();
    let dir = guard.path().to_path_buf();
    std::fs::create_dir_all(dir.join("ui")).unwrap();
    std::fs::write(
        dir.join("ui/a.lua"),
        format!(
            r#"rb.ui.panel.register("{panel}", {{
                 group = "sidebar",
                 render = function(ctx) return {{ kind = "text", text = "dev" }} end,
               }})"#
        ),
    )
    .unwrap();
    let info = serde_json::from_value(serde_json::json!({
        "name": "dev",
        "version": "1.0.0",
        "origin": { "kind": "session" },
        "root": dir.to_string_lossy(),
        "enabled": true,
        "halves": { "ui": true },
    }))
    .unwrap();
    (info, guard)
}

fn has_panel(runtime: &TuiRuntime, id: &str) -> bool {
    runtime.lua.registries.panels.lock().unwrap().contains(id)
}

fn marked(runtime: &TuiRuntime) -> bool {
    runtime
        .lua
        .raw()
        .globals()
        .get::<Option<i64>>("marker")
        .unwrap()
        .is_some()
}

#[tokio::test]
async fn a_session_with_a_project_ui_plugin_rebuilds_the_ui_and_keeps_the_transcript() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime
        .snapshot
        .transcript
        .messages
        .push(rb_schema::transcript::TranscriptMessage::user_text("hello"));
    runtime.surface.input.text = "a draft".to_string();
    let base: Vec<_> = runtime.ui_plugins.iter().map(|p| p.info.clone()).collect();
    runtime.lua.raw().globals().set("marker", 1).unwrap();

    // A session whose plugins are the ones the UI was built from keeps the VM.
    runtime.ui_build = crate::lua::UiBuild {
        infos: base.clone(),
        project: None,
        authority: crate::lua::SetAuthority::Daemon,
    };
    runtime.snapshot.plugin_set = base.clone();
    runtime.sync_ui_plugins().unwrap();
    assert!(marked(&runtime), "an equal set keeps the VM");

    // A session with a plugin that has a UI half builds the VM again.
    let mut with_dev = base.clone();
    let (dev, _dev_dir) = session_ui_plugin("dev_panel");
    with_dev.push(dev);
    runtime.snapshot.plugin_set = with_dev;
    runtime.sync_ui_plugins().unwrap();
    assert!(
        !marked(&runtime),
        "a different set builds the VM from scratch"
    );
    assert!(has_panel(&runtime, "dev_panel"));
    assert!(
        has_panel(&runtime, "transcript"),
        "the bundled UI is there too"
    );
    assert_eq!(runtime.snapshot.transcript.messages.len(), 1);
    assert_eq!(runtime.surface.input.text, "a draft");

    // Switching to a session without it builds the VM again, and the new
    // VM knows nothing of the plugin.
    runtime.lua.raw().globals().set("marker", 1).unwrap();
    runtime.snapshot.plugin_set = base;
    runtime.sync_ui_plugins().unwrap();
    assert!(!marked(&runtime));
    assert!(!has_panel(&runtime, "dev_panel"));
    assert_eq!(runtime.snapshot.transcript.messages.len(), 1);
    assert_eq!(runtime.surface.input.text, "a draft");
}

#[tokio::test]
async fn a_session_of_another_project_rebuilds_the_ui_with_that_projects_files() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime
        .snapshot
        .transcript
        .messages
        .push(rb_schema::transcript::TranscriptMessage::user_text("hello"));
    let base: Vec<_> = runtime.ui_plugins.iter().map(|p| p.info.clone()).collect();
    runtime.ui_build = crate::lua::UiBuild {
        infos: base.clone(),
        project: None,
        authority: crate::lua::SetAuthority::Daemon,
    };
    runtime.snapshot.plugin_set = base;
    runtime.lua.raw().globals().set("marker", 1).unwrap();
    let project = |name: &str, source: &str| rb_schema::plugin::ProjectConfig {
        root: format!("/projects/{name}"),
        trusted: true,
        files: [(
            format!("/projects/{name}/.rustbucket/init.lua"),
            source.to_string(),
        )]
        .into(),
    };
    let ran = |runtime: &TuiRuntime| -> Option<String> {
        runtime
            .lua
            .raw()
            .globals()
            .get::<Option<String>>("project_ran")
            .unwrap()
    };

    // Nothing changed: the VM stays.
    runtime.sync_ui_plugins().unwrap();
    assert!(marked(&runtime), "the same project keeps the VM");

    // A session of a trusted project runs that project's file.
    runtime.snapshot.project_config = Some(project("a", "project_ran = 'a'"));
    runtime.sync_ui_plugins().unwrap();
    assert!(!marked(&runtime), "a new project builds the VM again");
    assert_eq!(ran(&runtime).as_deref(), Some("a"));

    // The same project again keeps it.
    runtime.lua.raw().globals().set("marker", 1).unwrap();
    runtime.sync_ui_plugins().unwrap();
    assert!(marked(&runtime));

    // Another project, with other bytes, builds it again.
    runtime.snapshot.project_config = Some(project("b", "project_ran = 'b'"));
    runtime.sync_ui_plugins().unwrap();
    assert!(!marked(&runtime));
    assert_eq!(ran(&runtime).as_deref(), Some("b"));

    // The same root with edited bytes counts as another project.
    runtime.lua.raw().globals().set("marker", 1).unwrap();
    runtime.snapshot.project_config = Some(project("b", "project_ran = 'b2'"));
    runtime.sync_ui_plugins().unwrap();
    assert!(!marked(&runtime));
    assert_eq!(ran(&runtime).as_deref(), Some("b2"));

    // A session with no trusted project drops the project layer.
    runtime.snapshot.project_config = None;
    runtime.sync_ui_plugins().unwrap();
    assert_eq!(ran(&runtime), None);
    assert_eq!(runtime.snapshot.transcript.messages.len(), 1);
}

#[tokio::test]
async fn an_option_that_differs_between_the_sets_rebuilds_the_ui() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    let mut set: Vec<_> = runtime.ui_plugins.iter().map(|p| p.info.clone()).collect();
    runtime.lua.raw().globals().set("marker", 1).unwrap();
    for info in &mut set {
        if info.name == "themes" {
            info.opts = serde_json::json!({ "default": "nord" });
        }
    }
    runtime.snapshot.plugin_set = set;
    runtime.sync_ui_plugins().unwrap();
    assert!(!marked(&runtime));
    assert_eq!(
        runtime.lua.registries.themes.lock().unwrap().active_id(),
        Some("nord"),
        "the session's option reached the new VM"
    );
}

#[tokio::test]
async fn a_rebuild_with_a_broken_registry_still_loads_and_says_so() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    let mut set: Vec<_> = runtime.ui_plugins.iter().map(|p| p.info.clone()).collect();
    let (dev, _dev_dir) = session_ui_plugin("dev_panel");
    set.push(dev);
    let cfg = tempfile::tempdir().unwrap();
    std::fs::write(
        cfg.path().join("init.lua"),
        "rb.ui.layout.register('bad', { root = { direction = 'vertical', \
         children = { { panel = 'missing_panel', grow = 1 } } } })",
    )
    .unwrap();
    runtime.config_dir = cfg.path().to_path_buf();
    runtime.lua.raw().globals().set("marker", 1).unwrap();
    runtime.snapshot.plugin_set = set;
    runtime.sync_ui_plugins().unwrap();
    // The UI reflects the session: its plugin, with the entry that does not
    // hold together left out and an error that says so.
    assert!(!marked(&runtime));
    assert!(has_panel(&runtime, "dev_panel"));
    assert!(
        runtime
            .diagnostics
            .all()
            .iter()
            .any(|d| d.severity == UiDiagnosticSeverity::Error
                && d.message.contains("missing_panel")),
        "{:?}",
        runtime.diagnostics.all()
    );
}

#[tokio::test]
async fn session_opened_and_attach_accepted_rebuild_the_ui_and_keep_the_transcript_they_carry() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    let base: Vec<_> = runtime.ui_plugins.iter().map(|p| p.info.clone()).collect();
    let mut with_dev = base.clone();
    let (dev, _dev_dir) = session_ui_plugin("dev_panel");
    with_dev.push(dev);
    let history = vec![rb_schema::transcript::TranscriptMessage::user_text(
        "earlier",
    )];

    // A session with a project UI plugin opens.
    runtime
        .handle_server_event(ServerEvent::SessionOpened {
            earlier: 0,
            session_id: "s-dev".into(),
            messages: history.clone(),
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
            plugins: Some(with_dev.clone()),
            project: None,
        })
        .await
        .unwrap();
    assert!(has_panel(&runtime, "dev_panel"));
    assert_eq!(
        runtime.snapshot.transcript.messages.len(),
        1,
        "the history shows"
    );

    // Attaching to a session without it rebuilds again.
    runtime
        .handle_server_event(ServerEvent::AttachAccepted {
            earlier: 0,
            permission_mode: None,
            mode_stamp: None,
            session_id: "s-plain".into(),
            transcript: history.clone(),
            is_input_owner: true,
            provider: None,
            model: None,
            reasoning_effort: None,
            plugins: Some(base.clone()),
            project: None,
        })
        .await
        .unwrap();
    assert!(!has_panel(&runtime, "dev_panel"));
    assert!(has_panel(&runtime, "transcript"));
    assert_eq!(runtime.snapshot.transcript.messages.len(), 1);

    // A daemon that reports no plugins leaves the UI as it is.
    runtime.lua.raw().globals().set("marker", 1).unwrap();
    runtime
        .handle_server_event(ServerEvent::AttachAccepted {
            earlier: 0,
            permission_mode: None,
            mode_stamp: None,
            session_id: "s-old".into(),
            transcript: history,
            is_input_owner: true,
            provider: None,
            model: None,
            reasoning_effort: None,
            plugins: None,
            project: None,
        })
        .await
        .unwrap();
    assert!(marked(&runtime));
}

/// Regression: a payload's arrival copied the whole set of the view into the
/// UI's Lua, so a plugin that emitted often made the loop thread clone the
/// big payloads of the others each time.
#[tokio::test]
async fn a_payload_changes_only_its_own_entry_of_the_ui_state() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    // The view holds nothing under `big`, so a copy of its set would drop it.
    runtime.lua.registries.plugin_state.lock().unwrap().set(
        "big",
        "payload",
        serde_json::json!([1, 2, 3]),
    );
    runtime
        .handle_server_event(ServerEvent::Plugin {
            session_id: None,
            plugin: "todo".to_string(),
            name: "items".to_string(),
            payload: serde_json::json!(["a"]),
        })
        .await
        .unwrap();
    let held = runtime.lua.registries.plugin_state.clone();
    let state = move |plugin: &str, name: &str| held.lock().unwrap().get(plugin, name).cloned();
    assert_eq!(state("todo", "items"), Some(serde_json::json!(["a"])));
    assert_eq!(state("big", "payload"), Some(serde_json::json!([1, 2, 3])));

    runtime
        .handle_server_event(ServerEvent::Plugin {
            session_id: None,
            plugin: "todo".to_string(),
            name: "items".to_string(),
            payload: serde_json::Value::Null,
        })
        .await
        .unwrap();
    assert_eq!(state("todo", "items"), None, "null clears the name");
    assert!(state("big", "payload").is_some());
}

/// Regression: a rebuilt UI VM numbered its requests from 1 again, so the
/// reply to a request of the old VM reached a request of the new one.
#[tokio::test]
async fn a_rebuilt_ui_numbers_its_requests_after_the_old_one() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    let first = runtime
        .lua
        .eval_json("return rb.ui.request('todo', 'list', {})")
        .unwrap();
    assert_eq!(first, serde_json::json!(1));

    runtime.replace_lua_host(UiLuaHost::new().unwrap());
    runtime
        .lua
        .eval_json(
            "seen = 0
             return rb.ui.request('todo', 'list', {}, { on_reply = function() seen = seen + 1 end })",
        )
        .map(|id| assert_eq!(id, serde_json::json!(2)))
        .unwrap();

    // The old VM's reply arrives. Nothing of the new VM waits for it.
    runtime.plugin_reply(1, serde_json::json!("old"), None);
    assert_eq!(
        runtime.lua.eval_json("return seen").unwrap(),
        serde_json::json!(0)
    );
    runtime.plugin_reply(2, serde_json::json!("new"), None);
    assert_eq!(
        runtime.lua.eval_json("return seen").unwrap(),
        serde_json::json!(1)
    );
}

#[tokio::test]
async fn child_control_targets_live_child_without_switching_parent() {
    let (_dir, mut runtime, log) = make_runtime_logging().await;
    runtime.snapshot.runs.by_id.insert(
        "child".into(),
        serde_json::json!({
            "status": "running", "focus": "Review permissions", "agent_id": "explore"
        }),
    );
    runtime
        .dispatch_action(UiAction::LuaCallback {
            callback_id: "agents.control".into(),
        })
        .await
        .unwrap();
    runtime.sync_effects();
    runtime
        .handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
        .await
        .unwrap();
    assert!(
        matches!(sent(&log).await.as_slice(), [ClientRequest::ListPermissionModes { session_id, .. }] if session_id == "child"),
        "sent={:?}, snapshot={:?}, overlays={}",
        sent(&log).await,
        runtime.snapshot,
        runtime.lua_ui.overlays.len()
    );
    runtime
        .handle_server_event(ServerEvent::PermissionModeList {
            modes: vec![rb_ipc::PermissionModeInfo {
                name: "plan".into(),
                label: "Plan".into(),
                description: None,
            }],
            current: "regular".into(),
            picker_id: Some(1),
        })
        .await
        .unwrap();
    assert_eq!(runtime.snapshot.session_id.as_deref(), Some("s-1"));
    runtime
        .handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
        .await
        .unwrap();
    assert!(
        matches!(sent(&log).await.last(), Some(ClientRequest::SetPermissionMode { session_id, mode }) if session_id == "child" && mode == "plan")
    );
    runtime.snapshot.runs.by_id.clear();
    runtime
        .apply_command_result(CommandResult::Ipc(
            serde_json::json!({"SetPermissionMode": {"session_id": "child", "mode": "dangerous"}}),
        ))
        .await
        .unwrap();
    assert_eq!(
        sent(&log).await.len(),
        2,
        "stale controller cannot target another session"
    );
}

#[tokio::test]
async fn child_control_escape_and_stale_reply_keep_parent_approval() {
    let (_dir, mut runtime, log) = make_runtime_logging().await;
    runtime.snapshot.runs.by_id.insert(
        "child".into(),
        serde_json::json!({"status": "running", "focus": "Audit"}),
    );
    runtime.surface.mode = "approval".into();
    runtime
        .handle_key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::NONE))
        .await
        .unwrap();
    runtime.sync_effects();
    assert_eq!(runtime.lua_ui.overlays.len(), 1);
    runtime
        .handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
        .await
        .unwrap();
    assert!(runtime.lua_ui.overlays.is_empty());
    assert_eq!(runtime.surface.mode, "approval");
    assert!(sent(&log).await.is_empty());
    runtime
        .apply_command_result(CommandResult::UiAction("agent.control.child".into()))
        .await
        .unwrap();
    runtime.snapshot.runs.by_id.clear();
    runtime
        .handle_server_event(ServerEvent::PermissionModeList {
            modes: vec![],
            current: "dangerous".into(),
            picker_id: Some(1),
        })
        .await
        .unwrap();
    assert!(runtime.lua_ui.overlays.is_empty());
    assert_eq!(runtime.snapshot.permission.current_mode, None);
    assert_eq!(runtime.snapshot.session_id.as_deref(), Some("s-1"));
    assert_eq!(sent(&log).await.len(), 1);
}

#[tokio::test]
async fn bubbled_child_details_render_actual_cwd_and_complete_context() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    let mut item = shell_item("child-call");
    item.cwd = Some("/actual/grandchild/workspace".into());
    item.reason = "Agent inner (grandchild): needs approval".into();
    item.args =
        serde_json::json!({"command":"printf complete-context", "workdir":"relative-subdir"});
    item.served = true;
    runtime
        .handle_server_event(ServerEvent::BatchApprovalRequested {
            session_id: "s-1".into(),
            items: vec![item],
            held_allow: vec![],
        })
        .await
        .unwrap();
    runtime.surface.hidden_panels.insert("agents".into());
    runtime.surface.approval_expanded = true;
    runtime.surface.approval_details = true;
    let mut terminal = ratatui::Terminal::new(TestBackend::new(120, 50)).unwrap();
    terminal.draw(|frame| runtime.draw(frame).unwrap()).unwrap();
    let buffer = terminal.backend().buffer();
    let screen: String = (0..50)
        .map(|y| {
            let line: String = (0..120).map(|x| buffer[(x, y)].symbol()).collect();
            format!("{line}\n")
        })
        .collect();
    for detail in [
        "child: grandchild",
        "/actual/grandchild/workspace",
        "printf complete-context",
        "in relative-subdir",
        "regular",
    ] {
        assert!(screen.contains(detail), "missing {detail}: {screen}");
    }
    assert!(!screen.contains("not supplied for child"), "{screen}");
}

#[tokio::test]
async fn child_edit_approval_renders_proposed_diff_in_buffer_before_accept() {
    let (dir, mut runtime, mut rx) = make_runtime().await;
    let path = dir.path().join("unmodified");
    std::fs::write(&path, "before\n").unwrap();
    let args =
        serde_json::json!({"path":"unmodified", "old_string":"before", "new_string":"after"});
    runtime
        .handle_server_event(ServerEvent::BatchApprovalRequested {
            session_id: "s-1".into(),
            items: vec![BatchApprovalItem {
                tool_use_id: None,
                grants: None,
                cwd: Some(dir.path().to_string_lossy().into_owned()),
                approval_id: "ap-plan".into(),
                tool_name: "edit_file".into(),
                args: args.clone(),
                reason: "Agent worker: approval required".into(),
                mode: "regular".into(),
                matched_rules: vec![],
                has_preview: true,
                preview: Some(rb_schema::approval::ApprovalPreview {
                    tool_use_id: "edit".into(),
                    args,
                    text: "@@edit_file@@\nunmodified +1 -1\n@ -1,1 +1,1\n-1\tbefore\n+1\tafter"
                        .into(),
                    revision: Some("source revision".into()),
                }),
                choices: vec![],
                editable: Some("new_string".into()),
                served: true,
                auto_review: None,
            }],
            held_allow: vec![],
        })
        .await
        .unwrap();
    runtime
        .dispatch_action(UiAction::ApprovalToggleDetails)
        .await
        .unwrap();
    let mut terminal = ratatui::Terminal::new(TestBackend::new(100, 40)).unwrap();
    terminal.draw(|frame| runtime.draw(frame).unwrap()).unwrap();
    let text: String = terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect();
    assert!(text.contains("before") && text.contains("after"), "{text}");
    assert!(
        text.contains("@ -1,1 +1,1"),
        "the hunk header shows: {text}"
    );
    assert!(text.contains("+ 1 after"), "{text}");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "before\n");
    assert!(rx.try_recv().is_err(), "rendering must not approve");
    terminal.draw(|frame| runtime.draw(frame).unwrap()).unwrap();
    runtime
        .dispatch_action(UiAction::ApprovalRespond { approved: true })
        .await
        .unwrap();
    assert!(decision_sent(rx).await.approved);
}

#[tokio::test]
async fn leaving_a_childs_view_restores_the_draft_and_explicit_parent_steering() {
    let (_dir, mut runtime, log) = make_runtime_logging().await;
    runtime.surface.mode = "insert".into();
    runtime.surface.input.text = "retained parent draft".into();
    runtime.surface.input.cursor = 7;
    simulate_turn_in_progress(&mut runtime);
    runtime
        .snapshot
        .runs
        .by_id
        .insert("child".into(), serde_json::json!({"status":"running"}));
    runtime
        .apply_command_result(CommandResult::UiAction("agent.open.child".into()))
        .await
        .unwrap();
    // The words go to the child as they are.
    type_on_card(&mut runtime, "check the parser").await;
    runtime
        .handle_key(make_key(KeyCode::Enter, KeyModifiers::NONE))
        .await
        .unwrap();
    let requests = sent(&log).await;
    assert_eq!(requests.len(), 2, "{requests:?}");
    assert!(
        matches!(&requests[1], ClientRequest::SubmitInput { session_id, content, .. }
        if session_id == "child" && content == "check the parser")
    );
    // Esc returns to the parent, and never interrupts the parent's turn.
    runtime
        .handle_key(make_key(KeyCode::Esc, KeyModifiers::NONE))
        .await
        .unwrap();
    assert!(runtime.snapshot.observation.is_none());
    assert_eq!(runtime.snapshot.session_id.as_deref(), Some("s-1"));
    assert_eq!(runtime.surface.input.text, "retained parent draft");
    assert_eq!(runtime.surface.input.cursor, 7);
    assert_eq!(runtime.surface.mode, "insert");

    // Explicitly replace the retained draft; returning itself must never submit it.
    runtime.surface.input.text.clear();
    runtime.surface.input.cursor = 0;
    runtime.send_child_steer("child", "use tabs").await.unwrap();
    let requests = sent(&log).await;
    assert_eq!(
        requests.len(),
        4,
        "no Attach, Resume, SubmitInput or approval"
    );
    assert!(
        matches!(&requests[0], ClientRequest::WatchChild { parent_session_id, child_session_id, .. }
        if parent_session_id == "s-1" && child_session_id == "child")
    );
    assert!(matches!(&requests[2], ClientRequest::UnwatchChild { .. }));
    assert!(
        matches!(&requests[3], ClientRequest::ChildSteer { parent_id, child_id, action_id, message }
        if parent_id == "s-1" && child_id == "child" && !action_id.is_empty() && message == "use tabs")
    );
}

#[tokio::test]
async fn child_draft_text_keeps_the_main_inputs_weight() {
    let (_dir, mut runtime, _log) = make_runtime_logging().await;
    runtime.surface.mode = "insert".into();
    runtime.snapshot.runs.by_id.insert(
        "child".into(),
        serde_json::json!({"status":"running","alias":"parser-fix"}),
    );
    let mut terminal = ratatui::Terminal::new(TestBackend::new(100, 30)).unwrap();
    for child in [false, true] {
        if child {
            runtime
                .apply_command_result(CommandResult::UiAction("agent.open.child".into()))
                .await
                .unwrap();
        }
        type_on_card(&mut runtime, "Zebra").await;
        terminal.draw(|frame| runtime.draw(frame).unwrap()).unwrap();
        let text = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .find(|cell| cell.symbol() == "Z")
            .expect("the draft is visible");
        assert!(!text.modifier.contains(Modifier::BOLD), "child={child}");
    }
}

#[tokio::test]
async fn a_running_childs_view_is_a_live_editor_that_steers_it() {
    let (_dir, mut runtime, log) = make_runtime_logging().await;
    runtime.surface.mode = "insert".into();
    runtime.surface.input.text = "parent draft".into();
    runtime.surface.input.cursor = 6;
    runtime.snapshot.runs.by_id.insert(
        "child".into(),
        serde_json::json!({"status":"running","alias":"parser-fix"}),
    );
    runtime
        .apply_command_result(CommandResult::UiAction("agent.open.child".into()))
        .await
        .unwrap();
    let state = runtime.snapshot.to_json().unwrap();
    assert_eq!(state["observation"]["child_id"], "child");
    assert_eq!(state["observation"]["alias"], "parser-fix");
    assert_eq!(state["observation"]["running"], true);
    assert!(state["observation"].get("view").is_none());

    // The normal editing keys.
    runtime.surface.input.history.push("older message".into());
    type_on_card(&mut runtime, "ab").await;
    runtime
        .handle_key(make_key(KeyCode::Left, KeyModifiers::NONE))
        .await
        .unwrap();
    type_on_card(&mut runtime, "X").await;
    runtime
        .handle_key(make_key(KeyCode::Enter, KeyModifiers::SHIFT))
        .await
        .unwrap();
    type_on_card(&mut runtime, "!").await;
    runtime
        .handle_key(make_key(KeyCode::Up, KeyModifiers::NONE))
        .await
        .unwrap();
    runtime
        .handle_key(make_key(KeyCode::Down, KeyModifiers::NONE))
        .await
        .unwrap();
    assert_eq!(runtime.surface.input.text, "aX\n!b");
    assert!(sent(&log).await.len() == 1, "typing sends nothing");

    runtime
        .handle_key(make_key(KeyCode::Enter, KeyModifiers::NONE))
        .await
        .unwrap();
    let requests = sent(&log).await;
    assert_eq!(requests.len(), 2);
    assert!(
        matches!(&requests[1], ClientRequest::SubmitInput { session_id, content, delivery, client_msg_id, .. }
        if session_id == "child"
            && content == "aX\n!b"
            && *delivery == Delivery::Steer
            && !client_msg_id.is_empty())
    );
    assert!(runtime.surface.input.text.is_empty(), "the box is cleared");
    // Nothing to send, nothing sent.
    runtime
        .handle_key(make_key(KeyCode::Enter, KeyModifiers::NONE))
        .await
        .unwrap();
    assert_eq!(sent(&log).await.len(), 2);

    // Esc returns, and the main session has its draft back.
    type_on_card(&mut runtime, "half typed").await;
    runtime
        .handle_key(make_key(KeyCode::Esc, KeyModifiers::NONE))
        .await
        .unwrap();
    assert!(runtime.snapshot.observation.is_none());
    assert_eq!(runtime.surface.input.text, "parent draft");
    assert_eq!(runtime.surface.input.cursor, 6);
    assert!(runtime.surface.parent_draft.is_none());
    assert_eq!(
        runtime.snapshot.to_json().unwrap()["observation"],
        serde_json::Value::Null
    );

    // The next visit starts with an empty box, not the draft that was left.
    runtime
        .apply_command_result(CommandResult::UiAction("agent.open.child".into()))
        .await
        .unwrap();
    runtime.pump_ui_effects().await.unwrap();
    assert!(runtime.surface.input.text.is_empty());
    runtime
        .handle_key(make_key(KeyCode::Up, KeyModifiers::NONE))
        .await
        .unwrap();
    runtime.pump_ui_effects().await.unwrap();
    assert_eq!(runtime.surface.input.text, "aX\n!b");
    runtime
        .handle_key(make_key(KeyCode::Down, KeyModifiers::NONE))
        .await
        .unwrap();
    runtime.pump_ui_effects().await.unwrap();
    assert!(runtime.surface.input.text.is_empty());
    assert!(runtime.surface.focus.is_none());
    runtime
        .handle_key(make_key(KeyCode::Down, KeyModifiers::NONE))
        .await
        .unwrap();
    runtime.pump_ui_effects().await.unwrap();
    // Down re-enters at the viewed child. Move up to main and open it.
    runtime
        .handle_key(make_key(KeyCode::Up, KeyModifiers::NONE))
        .await
        .unwrap();
    runtime.pump_ui_effects().await.unwrap();
    runtime
        .handle_key(make_key(KeyCode::Enter, KeyModifiers::NONE))
        .await
        .unwrap();
    runtime.pump_ui_effects().await.unwrap();
    assert!(runtime.snapshot.observation.is_none());
    assert_eq!(runtime.surface.input.text, "parent draft");
}

/// A panel that takes the keys nothing binds, for the tests around one.
fn register_keyholder(runtime: &TuiRuntime) {
    runtime
        .lua
        .registries
        .panels
        .lock()
        .unwrap()
        .register(crate::panels::PanelSpec {
            id: "keyholder".into(),
            label: "keyholder".into(),
            description: None,
            input_context: None,
            min_width: 0,
            min_height: 0,
            focusable: true,
            captures_keys: true,
            group: None,
            renderer_id: None,
            prepare_id: None,
            source: "test".into(),
            enabled: true,
            on_input_id: None,
        })
        .unwrap();
}

#[tokio::test]
async fn only_a_shown_panel_that_captures_keys_holds_the_keyboard() {
    let (_dir, mut runtime, _log) = make_runtime_logging().await;
    register_keyholder(&runtime);
    runtime.surface.mode = "insert".into();
    assert!(!runtime.focus_captures_keys(), "no focus");
    runtime.surface.focus = Some("transcript".into());
    assert!(
        !runtime.focus_captures_keys(),
        "a panel that does not capture"
    );
    runtime.surface.focus = Some("keyholder".into());
    assert!(runtime.focus_captures_keys());

    runtime.surface.input.text = "draft".into();
    runtime.surface.input.cursor = 5;
    // The input's editing keys are not the panel's: while it holds the
    // keyboard they edit nothing.
    for code in [KeyCode::Backspace, KeyCode::Left, KeyCode::Enter] {
        runtime
            .handle_key(make_key(code, KeyModifiers::NONE))
            .await
            .unwrap();
    }
    assert_eq!(runtime.surface.input.text, "draft");
    assert_eq!(runtime.surface.input.cursor, 5);
    assert_eq!(runtime.surface.focus.as_deref(), Some("keyholder"));

    // The frame gives the keyboard back when the panel is not on screen.
    let mut terminal = ratatui::Terminal::new(TestBackend::new(100, 30)).unwrap();
    terminal.draw(|frame| runtime.draw(frame).unwrap()).unwrap();
    assert_eq!(runtime.surface.focus, None);
    type_on_card(&mut runtime, "!").await;
    assert_eq!(runtime.surface.input.text, "draft!");
}

#[tokio::test]
async fn typing_while_a_panel_holds_the_keyboard_goes_to_the_input() {
    let (_dir, mut runtime, _log) = make_runtime_logging().await;
    register_keyholder(&runtime);
    runtime.surface.mode = "insert".into();
    runtime.surface.focus = Some("keyholder".into());
    // A binding of the panel's own context keeps driving it: the arrows
    // navigate the list, they do not edit the input.
    runtime
        .lua
        .eval_json(
            r#"rb.ui.keymap.set("insert", "<Down>", "input.move_start",
               { context = "keyholder" }); return true"#,
        )
        .unwrap();

    // A plain character nothing binds hands the keyboard back to the input
    // and lands in the draft as if typed there.
    type_on_card(&mut runtime, "hi").await;
    assert_eq!(runtime.surface.focus, None, "typing returns to the input");
    assert_eq!(runtime.surface.input.text, "hi");
    assert_eq!(runtime.surface.input.cursor, 2);

    runtime.surface.focus = Some("keyholder".into());
    runtime
        .handle_key(make_key(KeyCode::Down, KeyModifiers::NONE))
        .await
        .unwrap();
    assert_eq!(
        runtime.surface.focus.as_deref(),
        Some("keyholder"),
        "the panel's own key keeps the keyboard"
    );
    assert_eq!(
        runtime.surface.input.cursor, 0,
        "Down ran the panel's binding, not the input's"
    );

    // A chord with Ctrl that nothing binds is neither typed nor rerouted.
    runtime
        .handle_key(make_key(KeyCode::Char('x'), KeyModifiers::CONTROL))
        .await
        .unwrap();
    assert_eq!(runtime.surface.input.text, "hi");
    assert_eq!(runtime.surface.input.cursor, 0);
    assert_eq!(runtime.surface.focus.as_deref(), Some("keyholder"));
}

/// A Lua function bound to the keymap after the load — what a rebinding kit
/// panel does — fires while a capturing panel holds the keyboard: the key
/// drives the panel, it does not fall through to the input. The `unset` of
/// a rebind makes the key unbound again, and then it does fall through.
#[tokio::test]
async fn a_function_bound_after_load_fires_in_a_capturing_panel() {
    let (_dir, mut runtime, _log) = make_runtime_logging().await;
    register_keyholder(&runtime);
    runtime.surface.mode = "insert".into();
    runtime.surface.focus = Some("keyholder".into());
    runtime
        .lua
        .eval_json(
            r#"_G.fired = 0
               rb.ui.keymap.set("insert", "g", function() _G.fired = _G.fired + 1 end,
                 { context = "keyholder" })
               return true"#,
        )
        .unwrap();

    runtime
        .handle_key(make_key(KeyCode::Char('g'), KeyModifiers::NONE))
        .await
        .unwrap();
    assert_eq!(
        runtime.surface.focus.as_deref(),
        Some("keyholder"),
        "the bound key drives the panel"
    );
    assert_eq!(runtime.surface.input.text, "", "nothing was typed");
    let fired = runtime
        .lua
        .eval_json("return _G.fired")
        .unwrap()
        .as_u64()
        .expect("a number");
    assert_eq!(fired, 1, "the function bound after load fired");

    // The rebind's unset unbinds the key: a printable key nothing binds
    // hands the keyboard back to the input and is typed there.
    runtime
        .lua
        .eval_json(
            r#"rb.ui.keymap.unset("insert", "g", { context = "keyholder" })
               return true"#,
        )
        .unwrap();
    runtime
        .handle_key(make_key(KeyCode::Char('g'), KeyModifiers::NONE))
        .await
        .unwrap();
    assert_eq!(
        runtime.surface.focus, None,
        "the unbound key returns to the input"
    );
    assert_eq!(runtime.surface.input.text, "g");
    let fired = runtime
        .lua
        .eval_json("return _G.fired")
        .unwrap()
        .as_u64()
        .expect("a number");
    assert_eq!(fired, 1, "the unset key no longer fires");
}

/// The approvals of the session tree come to the top-level session, a
/// child's included, and the card names the agent that asks. A child's view
/// shows the card and answers it as the main view does, once it is on
/// screen.
#[tokio::test]
async fn a_childs_view_shows_the_approval_card_and_answers_it() {
    let (_dir, mut runtime, log) = make_runtime_logging().await;
    runtime.surface.mode = "insert".into();
    runtime.snapshot.runs.by_id.insert(
        "child".into(),
        serde_json::json!({"status":"running","alias":"c"}),
    );
    runtime
        .apply_command_result(CommandResult::UiAction("agent.open.child".into()))
        .await
        .unwrap();
    runtime
        .handle_server_event(ServerEvent::BatchApprovalRequested {
            session_id: "s-1".into(),
            items: vec![plan_item()],
            held_allow: vec![],
        })
        .await
        .unwrap();
    assert!(runtime.snapshot.observation.is_some());
    assert_eq!(runtime.surface.mode, "approval");
    assert!(
        !runtime.snapshot.to_json().unwrap()["approval"]["batch"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    let mut terminal = ratatui::Terminal::new(TestBackend::new(120, 36)).unwrap();
    terminal.draw(|frame| runtime.draw(frame).unwrap()).unwrap();
    let rendered = screen_rows(&terminal).join("\n");
    assert!(rendered.contains("1. Add the flag."), "{rendered}");
    runtime.surface.approval_quiet = Default::default();
    runtime
        .handle_key(make_key(KeyCode::Char('y'), KeyModifiers::NONE))
        .await
        .unwrap();
    let requests = sent(&log).await;
    assert!(
        matches!(
            requests.as_slice(),
            [
                ClientRequest::WatchChild { .. },
                ClientRequest::BatchApprovalResponse { session_id, .. },
            ] if session_id == "s-1"
        ),
        "{requests:?}"
    );
    assert!(runtime.snapshot.observation.is_some(), "still on the child");
}

#[tokio::test]
async fn a_refused_watch_gives_the_parents_draft_back_at_once() {
    let (_dir, mut runtime, _log) = make_runtime_logging().await;
    runtime.surface.mode = "insert".into();
    runtime.surface.input.text = "parent draft".into();
    runtime.surface.input.cursor = 6;
    runtime.snapshot.runs.by_id.insert(
        "child".into(),
        serde_json::json!({"status":"running","alias":"c"}),
    );
    runtime
        .apply_command_result(CommandResult::UiAction("agent.open.child".into()))
        .await
        .unwrap();
    assert!(runtime.surface.input.text.is_empty());
    let observer_id = runtime
        .snapshot
        .observation
        .as_ref()
        .unwrap()
        .observer_id
        .clone();
    runtime
        .handle_server_event(ServerEvent::ChildObservationRejected {
            observer_id,
            parent_session_id: "s-1".into(),
            child_session_id: "child".into(),
            reason: "gone".into(),
        })
        .await
        .unwrap();
    assert!(runtime.snapshot.observation.is_none());
    assert_eq!(runtime.surface.input.text, "parent draft");
    assert_eq!(runtime.surface.input.cursor, 6);
    assert!(runtime.surface.parent_draft.is_none());
}

#[tokio::test]
async fn clearing_a_childs_box_keeps_the_parents_pictures() {
    let (_dir, mut runtime, _log) = make_runtime_logging().await;
    runtime.surface.mode = "insert".into();
    runtime.surface.attachments.push(pasted_picture());
    runtime.snapshot.runs.by_id.insert(
        "child".into(),
        serde_json::json!({"status":"running","alias":"c"}),
    );
    runtime
        .apply_command_result(CommandResult::UiAction("agent.open.child".into()))
        .await
        .unwrap();
    runtime
        .dispatch_action(UiAction::Input(InputAction::Clear))
        .await
        .unwrap();
    assert_eq!(runtime.surface.attachments.len(), 1);
}

/// A roster row the tests can hand the daemon's way: `RunList` carries
/// these.
fn child_run(id: &str, status: rb_ipc::AgentRunStatus, depth: u32) -> rb_ipc::RunInfo {
    serde_json::from_value(serde_json::json!({
        "run_id": id,
        "parent_session_id": if depth == 0 { "s-1" } else { "mid" },
        "agent": "explore",
        "status": status,
        "message": null,
        "alias": id,
        "depth": depth,
    }))
    .unwrap()
}

/// A message typed to a child that finished resumes it, and the view
/// follows the new run once the roster says it runs again. The draft typed
/// meanwhile stays.
#[tokio::test]
async fn a_message_to_a_finished_child_resumes_it_and_the_view_follows() {
    let (_dir, mut runtime, log) = make_runtime_logging().await;
    runtime.surface.mode = "insert".into();
    runtime
        .handle_server_event(ServerEvent::RunList {
            runs: vec![child_run("child", rb_ipc::AgentRunStatus::Succeeded, 0)],
        })
        .await
        .unwrap();
    runtime
        .apply_command_result(CommandResult::UiAction("agent.open.child".into()))
        .await
        .unwrap();
    let first = runtime
        .snapshot
        .observation
        .as_ref()
        .unwrap()
        .observer_id
        .clone();
    runtime
        .handle_server_event(ServerEvent::ChildObservation {
            observer_id: first.clone(),
            parent_session_id: "s-1".into(),
            child_session_id: "child".into(),
            snapshot: true,
            events: Vec::new(),
            ended: true,
            earlier: 0,
        })
        .await
        .unwrap();
    type_on_card(&mut runtime, "also cover crlf").await;
    runtime
        .handle_key(make_key(KeyCode::Enter, KeyModifiers::NONE))
        .await
        .unwrap();
    assert!(runtime.surface.input.text.is_empty());
    type_on_card(&mut runtime, "next").await;

    // The daemon started the run: the roster says it runs.
    runtime
        .handle_server_event(ServerEvent::RunList {
            runs: vec![child_run("child", rb_ipc::AgentRunStatus::Running, 0)],
        })
        .await
        .unwrap();
    let observation = runtime.snapshot.observation.as_ref().expect("still on it");
    assert_ne!(observation.observer_id, first, "a new watch");
    assert!(!observation.ended);
    assert_eq!(runtime.surface.input.text, "next", "the draft stays");
    let requests = sent(&log).await;
    assert!(
        matches!(
            requests.as_slice(),
            [
                ClientRequest::WatchChild { .. },
                ClientRequest::SubmitInput { session_id: child_session_id, content: message, .. },
                ClientRequest::UnwatchChild { observer_id },
                ClientRequest::WatchChild { child_session_id: again, .. },
            ] if child_session_id == "child"
                && message == "also cover crlf"
                && *observer_id == first
                && again == "child"
        ),
        "{requests:?}"
    );
}

/// A child of a child takes input as any session does: the message goes to
/// its own session, and Ctrl-C interrupts its own turn.
#[tokio::test]
async fn a_nested_child_takes_input_as_any_session() {
    let (_dir, mut runtime, log) = make_runtime_logging().await;
    runtime.surface.mode = "insert".into();
    runtime
        .handle_server_event(ServerEvent::RunList {
            runs: vec![
                child_run("mid", rb_ipc::AgentRunStatus::Running, 0),
                child_run("deep", rb_ipc::AgentRunStatus::Running, 1),
            ],
        })
        .await
        .unwrap();
    runtime
        .apply_command_result(CommandResult::UiAction("agent.open.deep".into()))
        .await
        .unwrap();
    type_on_card(&mut runtime, "hello").await;
    runtime
        .handle_key(make_key(KeyCode::Enter, KeyModifiers::NONE))
        .await
        .unwrap();
    assert!(runtime.surface.input.text.is_empty());
    runtime
        .handle_key(make_key(KeyCode::Char('c'), KeyModifiers::CONTROL))
        .await
        .unwrap();
    let requests = sent(&log).await;
    assert!(
        matches!(
            requests.as_slice(),
            [
                ClientRequest::WatchChild { .. },
                ClientRequest::SubmitInput { session_id: to, content, .. },
                ClientRequest::CancelTurn { session_id: cancelled },
            ] if to == "deep" && content == "hello" && cancelled == "deep"
        ),
        "{requests:?}"
    );
}

/// A command that acts on the attached session would act on the main
/// session from a child's view: a daemon command (it may start a turn there)
/// and a UI command marked `session`. The view refuses both and names the
/// way back. A UI-only command still runs.
#[tokio::test]
async fn session_commands_are_refused_in_a_childs_view() {
    let (_dir, mut runtime, log) = make_runtime_logging().await;
    runtime.surface.mode = "insert".into();
    runtime.surface.input.text = "parent draft".into();
    runtime.surface.input.cursor = 6;
    runtime.snapshot.runs.by_id.insert(
        "child".into(),
        serde_json::json!({"status":"running","alias":"c"}),
    );
    register_compact(&mut runtime).await;
    runtime
        .apply_command_result(CommandResult::UiAction("agent.open.child".into()))
        .await
        .unwrap();
    runtime.surface.input.text = "/compact".into();
    runtime.surface.input.cursor = runtime.surface.input.text.len();
    runtime
        .dispatch_action(UiAction::Input(InputAction::Submit))
        .await
        .unwrap();
    assert!(last_notice(&runtime).contains("acts on the main session"));
    assert!(runtime.snapshot.observation.is_some());
    for line in ["/mode plan", "/rewind", "/model other"] {
        runtime.surface.input.text = line.into();
        runtime.surface.input.cursor = line.len();
        runtime
            .dispatch_action(UiAction::Input(InputAction::Submit))
            .await
            .unwrap();
        assert!(
            last_notice(&runtime).contains("acts on the main session"),
            "{line}"
        );
    }

    runtime
        .handle_key(make_key(KeyCode::Esc, KeyModifiers::NONE))
        .await
        .unwrap();
    assert!(runtime.snapshot.observation.is_none());
    assert_eq!(runtime.surface.input.text, "parent draft");
    let requests = sent(&log).await;
    assert!(
        matches!(
            requests.as_slice(),
            [
                ClientRequest::WatchChild { .. },
                ClientRequest::UnwatchChild { .. }
            ]
        ),
        "no RunCommand, SetPermissionMode, SetModel or rewind: {requests:?}"
    );
}

// -----------------------------------------------------------------------
// Input durability: the draft, its pictures, and the id of a sent message
// -----------------------------------------------------------------------

/// A picture waiting under its `[Image #1]` chip, as a paste leaves it.
fn pasted_picture() -> Attachment {
    use base64::Engine as _;
    Attachment {
        number: 1,
        image: rb_ipc::ImageInput::Upload(rb_ipc::ImagePayload {
            name: "Image #1".into(),
            media_type: "image/png".into(),
            data: base64::engine::general_purpose::STANDARD.encode(b"not really png"),
        }),
    }
}

#[tokio::test]
async fn a_send_failure_keeps_the_message_and_pictures_under_the_same_id() {
    let (client, _daemon) = test_client_disconnected().await;
    let mut runtime = make_runtime_with_client(client);
    runtime.snapshot.connection = runtime.connected_view();
    runtime.surface.input.text = "look [Image #1]".into();
    runtime.surface.input.cursor = runtime.surface.input.text.len();
    runtime.surface.attachments.push(pasted_picture());

    runtime
        .handle_input_action(InputAction::Submit)
        .await
        .unwrap();

    // A failed socket write is ambiguous: do not mint a second id by
    // returning an editable copy. Preserve bytes for the same-id retry.
    assert!(runtime.surface.input.text.is_empty());
    assert!(runtime.surface.attachments.is_empty());
    assert_eq!(runtime.surface.pending_submissions.len(), 1);
    let pending = &runtime.surface.pending_submissions[0];
    assert_eq!(pending.content, "look [Image #1]");
    assert_eq!(pending.attachments.len(), 1);
    assert_eq!(pending.images.len(), 1);
    assert!(
        runtime
            .snapshot
            .daemon
            .status
            .starts_with("admission unknown")
    );
    assert!(runtime.surface.waiting_since.is_none());
    assert!(!runtime.snapshot.transcript.streaming.waiting);
}

/// A message was sent, the daemon then went away before the
/// acknowledgement, and a successor daemon picked the session up from
/// disk. `ack` answers the submission first. Returns the runtime, the
/// successor's daemon end, and the id the message was sent under when it
/// was never acknowledged.
async fn reconnect_around_a_submission(ack: bool) -> (TuiRuntime, MemoryDaemon, Option<String>) {
    use rb_client::reconnect::testing::session_opened;
    use rb_client::reconnect::{ReattachKind, Reattached, ReconnectUpdate};

    let (link, mut daemon) = memory_link(TEST_BUILD);
    let mut runtime = make_runtime_with_client(link);
    runtime.surface.input.text = "still going?".into();
    runtime
        .handle_input_action(InputAction::Submit)
        .await
        .unwrap();
    let (id, request) = daemon.next_request().await.expect("the submission");
    let ClientRequest::SubmitInput { client_msg_id, .. } = request else {
        panic!("not a submission: {request:?}");
    };
    let sent_id = if ack {
        daemon.reply(
            id,
            vec![ServerEvent::InputAdmitted {
                session_id: "s-1".into(),
                client_msg_id: client_msg_id.clone(),
                seq: 1,
                delivery: Delivery::Steer,
                outcome: rb_ipc::Admission::Pending,
                note: None,
            }],
        );
        let event = runtime
            .client
            .next_event()
            .await
            .expect("the acknowledgement");
        runtime.handle_server_event(event).await.unwrap();
        assert!(runtime.surface.pending_submissions.is_empty());
        None
    } else {
        assert_eq!(runtime.surface.pending_submissions.len(), 1);
        Some(client_msg_id)
    };
    daemon.hang_up();

    let (next_link, successor) = memory_link(TEST_BUILD);
    let done = Reattached {
        client: Box::new(next_link),
        resync: session_opened(&[]),
        rest: Vec::new(),
        kind: ReattachKind::Reopened,
        daemon_version: Some(TEST_BUILD.into()),
    };
    runtime
        .apply_reconnect_update(Some(ReconnectUpdate::Done(Box::new(done))))
        .await
        .unwrap();
    (runtime, successor, sent_id)
}

#[tokio::test]
async fn an_unacknowledged_message_resends_under_its_id_after_a_reconnect() {
    let (runtime, mut successor, sent_id) = reconnect_around_a_submission(false).await;
    let sent_id = sent_id.expect("sent without an acknowledgement");

    // The resend carries the id the daemon dedups on, with the message as
    // it was: one the lost link did deliver is answered a duplicate, one it
    // did not is admitted now. Either way the message exists once.
    let (_, request) = successor.next_request().await.expect("the resend");
    let ClientRequest::SubmitInput {
        client_msg_id,
        content,
        ..
    } = request
    else {
        panic!("not a submission: {request:?}");
    };
    assert_eq!(client_msg_id, sent_id);
    assert_eq!(content, "still going?");
    assert!(
        runtime.surface.input.text.is_empty(),
        "the draft was sent, so it is not also restored to the box"
    );
}

#[tokio::test]
async fn child_steering_ui_sends_only_typed_request_for_explicit_parent() {
    let (_dir, mut runtime, log) = make_runtime_logging().await;
    runtime.surface.mode = "approval".into();
    runtime.send_child_steer("child", "use tabs").await.unwrap();
    let requests = sent(&log).await;
    assert_eq!(requests.len(), 1);
    assert!(
        matches!(&requests[0], ClientRequest::ChildSteer { parent_id, child_id, action_id, message }
        if parent_id == "s-1" && child_id == "child" && !action_id.is_empty() && message == "use tabs")
    );
    assert_eq!(runtime.snapshot.session_id.as_deref(), Some("s-1"));
    assert_eq!(runtime.surface.mode, "approval");
}

#[tokio::test]
async fn child_resume_ui_sends_one_typed_request_for_the_attached_parent() {
    let (_dir, mut runtime, log) = make_runtime_logging().await;
    runtime.surface.mode = "approval".into();
    runtime
        .send_child_resume("child", "also cover CRLF")
        .await
        .unwrap();
    let requests = sent(&log).await;
    assert_eq!(requests.len(), 1);
    assert!(matches!(&requests[0], ClientRequest::ResumeChild {
            parent_session_id, child_session_id, action_id, message,
        }
        if parent_session_id == "s-1"
            && child_session_id == "child"
            && !action_id.is_empty()
            && message == "also cover CRLF"));
    assert_eq!(runtime.snapshot.session_id.as_deref(), Some("s-1"));
    assert_eq!(runtime.surface.mode, "approval");
}

#[tokio::test]
async fn an_acknowledged_message_is_not_resent_after_a_disconnect() {
    let (_runtime, mut successor, sent_id) = reconnect_around_a_submission(true).await;
    assert!(sent_id.is_none(), "the acknowledgement cleared the wait");
    assert!(
        tokio::time::timeout(Duration::from_millis(100), successor.next_request())
            .await
            .is_err(),
        "nothing is replayed for a message the daemon owns"
    );
}

#[tokio::test]
async fn a_submission_still_waiting_stays_with_the_session_it_was_sent_to() {
    let (_dir, mut runtime, log) = make_runtime_logging().await;
    runtime.surface.input.text = "for this session".into();
    runtime
        .handle_input_action(InputAction::Submit)
        .await
        .unwrap();
    assert_eq!(sent(&log).await.len(), 1);
    assert_eq!(runtime.surface.pending_submissions.len(), 1);

    // The user leaves the session: the message stays with the one it was
    // sent to — it may already be admitted there — instead of being
    // replayed into the next one.
    runtime.return_queue_to_input();
    assert_eq!(runtime.surface.pending_submissions.len(), 1);
    assert_eq!(runtime.surface.pending_submissions[0].session_id, "s-1");
}

#[tokio::test]
async fn pending_input_survives_three_disconnects_before_ack() {
    use rb_client::reconnect::testing::session_opened;
    use rb_client::reconnect::{ReattachKind, Reattached, ReconnectUpdate};
    let (mut runtime, mut daemon, sent_id) = reconnect_around_a_submission(false).await;
    let sent_id = sent_id.unwrap();
    for _ in 0..3 {
        let (_, request) = daemon.next_request().await.unwrap();
        assert!(
            matches!(request, ClientRequest::SubmitInput { client_msg_id, .. } if client_msg_id == sent_id)
        );
        assert_eq!(runtime.surface.pending_submissions.len(), 1);
        daemon.hang_up();
        let (link, next) = memory_link(TEST_BUILD);
        runtime
            .apply_reconnect_update(Some(ReconnectUpdate::Done(Box::new(Reattached {
                client: Box::new(link),
                resync: session_opened(&[]),
                rest: Vec::new(),
                kind: ReattachKind::Reopened,
                daemon_version: Some(TEST_BUILD.into()),
            }))))
            .await
            .unwrap();
        daemon = next;
    }
    runtime
        .handle_server_event(ServerEvent::InputAdmitted {
            session_id: "s-1".into(),
            client_msg_id: sent_id,
            seq: 1,
            delivery: Delivery::Steer,
            outcome: rb_ipc::Admission::Duplicate,
            note: None,
        })
        .await
        .unwrap();
    assert!(runtime.surface.pending_submissions.is_empty());
}

#[tokio::test]
async fn rejected_input_restores_text_and_images_without_replay_or_chip_collision() {
    let (link, mut daemon) = memory_link(TEST_BUILD);
    let mut runtime = make_runtime_with_client(link);
    runtime.surface.input.text = "original [Image #1]".into();
    runtime.surface.attachments.push(pasted_picture());
    runtime
        .handle_input_action(InputAction::Submit)
        .await
        .unwrap();
    let (_, request) = daemon.next_request().await.unwrap();
    let ClientRequest::SubmitInput { client_msg_id, .. } = request else {
        panic!()
    };
    runtime.surface.input.text = "new draft [Image #1]".into();
    runtime.surface.attachments.push(pasted_picture());
    runtime
        .handle_server_event(ServerEvent::InputRejected {
            session_id: "s-1".into(),
            client_msg_id,
            message: "queue full".into(),
        })
        .await
        .unwrap();
    assert!(
        !runtime.is_agent_running(),
        "the failed submit owned the spinner"
    );
    assert_eq!(
        runtime.surface.input.text,
        "original [Image #2]\nnew draft [Image #1]"
    );
    assert_eq!(runtime.surface.attachments.len(), 2);
    assert!(
        runtime
            .chips_without_pictures(&runtime.surface.input.text)
            .is_empty()
    );
    assert!(runtime.surface.pending_submissions.is_empty());
    runtime.retry_pending_submissions().await;
    assert!(
        tokio::time::timeout(Duration::from_millis(20), daemon.next_request())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn rejecting_an_image_steer_keeps_the_original_turn_cancellable() {
    let (link, mut daemon) = memory_link(TEST_BUILD);
    let mut runtime = make_runtime_with_client(link);
    runtime
        .handle_server_event(ServerEvent::AssistantMessageStart)
        .await
        .unwrap();
    assert!(runtime.is_agent_running());
    let id = submit_picture(&mut runtime).await;
    assert!(matches!(
        daemon.next_request().await.unwrap().1,
        ClientRequest::SubmitInput { .. }
    ));
    runtime
        .handle_server_event(reject_picture(id))
        .await
        .unwrap();
    assert!(runtime.is_agent_running());
    assert_eq!(runtime.surface.attachments.len(), 1);
    runtime
        .handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
        .await
        .unwrap();
    let (_, req) = tokio::time::timeout(Duration::from_secs(5), daemon.next_request())
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(req, ClientRequest::InterruptForQueue { ref session_id, .. } if session_id == "s-1"),
        "{req:?}"
    );
}

async fn submit_picture(runtime: &mut TuiRuntime) -> String {
    runtime.surface.input.text = "original [Image #1]".into();
    runtime.surface.attachments.push(pasted_picture());
    runtime
        .handle_input_action(InputAction::Submit)
        .await
        .unwrap();
    runtime.surface.pending_submissions[0].client_msg_id.clone()
}

fn reject_picture(client_msg_id: String) -> ServerEvent {
    ServerEvent::InputRejected {
        session_id: "s-1".into(),
        client_msg_id,
        message: "blocked".into(),
    }
}

#[tokio::test]
async fn pending_image_acknowledged_during_new_session_does_not_block_restart() {
    let (link, daemon) = memory_link(TEST_BUILD);
    let mut runtime = make_runtime_with_client(link);
    knows_a_model(&mut runtime);
    let client_msg_id = submit_picture(&mut runtime).await;
    daemon.push(ServerEvent::InputAdmitted {
        session_id: "s-1".into(),
        client_msg_id: client_msg_id.clone(),
        seq: 1,
        delivery: Delivery::Steer,
        outcome: rb_ipc::Admission::Pending,
        note: None,
    });
    opens_what_is_asked(daemon);
    runtime.open_new_session().await.unwrap();
    assert_eq!(runtime.snapshot.session_id.as_deref(), Some("new-session"));
    runtime.check_restart_input().unwrap();
    assert!(!runtime.is_agent_running());

    // The old session's queued message can still start a turn after we left.
    runtime
        .handle_server_event(ServerEvent::InputDelivered {
            session_id: "s-1".into(),
            client_msg_id,
            seq: 1,
            delivery: Delivery::Steer,
            starts_turn: true,
        })
        .await
        .unwrap();
    assert!(!runtime.is_agent_running());
}

#[tokio::test]
async fn pending_image_rejected_during_resume_returns_only_to_its_own_session() {
    let (link, daemon) = memory_link(TEST_BUILD);
    let mut runtime = make_runtime_with_client(link);
    let id = submit_picture(&mut runtime).await;
    daemon.push(reject_picture(id));
    let requests = opens_what_is_asked(daemon);
    assert!(runtime.switch_session("s-2".into(), false).await.unwrap());
    assert!(runtime.surface.input.text.is_empty());
    assert!(runtime.surface.attachments.is_empty());
    let error = runtime.check_restart_input().unwrap_err().to_string();
    assert!(
        error.contains("s-1") && error.contains("rejected"),
        "{error}"
    );

    assert!(runtime.switch_session("s-1".into(), false).await.unwrap());
    assert_eq!(runtime.surface.input.text, "original [Image #1]");
    assert_eq!(runtime.surface.attachments.len(), 1);
    assert!(runtime.surface.pending_submissions.is_empty());
    assert_eq!(
        sent(&requests)
            .await
            .iter()
            .filter(|r| matches!(r, ClientRequest::SubmitInput { .. }))
            .count(),
        1,
        "never resend a rejected draft"
    );
}

#[tokio::test]
async fn pending_image_rejected_while_observing_a_child_returns_with_the_parent_draft() {
    let (_dir, mut runtime, _log) = make_runtime_logging().await;
    let id = submit_picture(&mut runtime).await;
    runtime.surface.input.text = "new [Image #1]".into();
    runtime.surface.attachments.push(pasted_picture());
    runtime
        .begin_child_observation("child".into())
        .await
        .unwrap();
    runtime.surface.input.text = "for child".into();
    runtime
        .handle_server_event(reject_picture(id))
        .await
        .unwrap();
    assert_eq!(runtime.surface.input.text, "for child");
    runtime.leave_child_observation().await.unwrap();
    assert_eq!(
        runtime.surface.input.text,
        "original [Image #2]\nnew [Image #1]"
    );
    assert_eq!(runtime.surface.attachments.len(), 2);
    assert!(runtime.surface.pending_submissions.is_empty());
}

#[tokio::test]
async fn pending_input_only_retries_and_recovers_in_its_original_session() {
    let (link, mut daemon) = memory_link(TEST_BUILD);
    let mut runtime = make_runtime_with_client(link);
    runtime.surface.input.text = "original [Image #1]".into();
    runtime.surface.attachments.push(pasted_picture());
    runtime
        .handle_input_action(InputAction::Submit)
        .await
        .unwrap();
    let (_, request) = daemon.next_request().await.unwrap();
    let ClientRequest::SubmitInput { client_msg_id, .. } = request else {
        panic!()
    };
    runtime.return_queue_to_input();
    runtime.snapshot.session_id = Some("other-root".into());
    runtime.retry_pending_submissions().await;
    assert!(
        tokio::time::timeout(Duration::from_millis(20), daemon.next_request())
            .await
            .is_err()
    );
    assert_eq!(runtime.surface.pending_submissions.len(), 1);
    runtime.snapshot.session_id = Some("s-1".into());
    runtime.retry_pending_submissions().await;
    let (_, request) = daemon.next_request().await.unwrap();
    assert!(
        matches!(request, ClientRequest::SubmitInput { session_id, client_msg_id: id, .. }
        if session_id == "s-1" && id == client_msg_id)
    );
    runtime.snapshot.session_id = Some("other-root".into());
    runtime
        .handle_server_event(ServerEvent::InputRejected {
            session_id: "s-1".into(),
            client_msg_id,
            message: "blocked".into(),
        })
        .await
        .unwrap();
    assert!(runtime.surface.input.text.is_empty());
    assert!(runtime.surface.attachments.is_empty());
    assert_eq!(runtime.surface.pending_submissions.len(), 1);
    runtime.snapshot.session_id = Some("s-1".into());
    runtime.retry_pending_submissions().await;
    assert_eq!(runtime.surface.input.text, "original [Image #1]");
    assert_eq!(runtime.surface.attachments.len(), 1);
    assert!(runtime.surface.pending_submissions.is_empty());
    assert!(
        tokio::time::timeout(Duration::from_millis(20), daemon.next_request())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn uncertain_input_keeps_original_id_text_and_images_until_ack() {
    let (link, mut daemon) = memory_link(TEST_BUILD);
    let mut runtime = make_runtime_with_client(link);
    runtime.surface.input.text = "original [Image #1]".into();
    runtime.surface.attachments.push(pasted_picture());
    runtime
        .handle_input_action(InputAction::Submit)
        .await
        .unwrap();
    let (_, request) = daemon.next_request().await.unwrap();
    let ClientRequest::SubmitInput {
        client_msg_id,
        images,
        ..
    } = request
    else {
        panic!()
    };
    runtime
        .handle_server_event(ServerEvent::InputAdmissionUncertain {
            session_id: "s-1".into(),
            client_msg_id: client_msg_id.clone(),
            message: "directory sync failed".into(),
        })
        .await
        .unwrap();
    assert!(runtime.surface.input.text.is_empty());
    assert_eq!(runtime.surface.pending_submissions.len(), 1);
    runtime.retry_pending_submissions().await;
    let (_, request) = daemon.next_request().await.unwrap();
    let ClientRequest::SubmitInput {
        client_msg_id: retry_id,
        images: retry_images,
        content,
        ..
    } = request
    else {
        panic!()
    };
    assert_eq!(retry_id, client_msg_id);
    assert_eq!(retry_images, images);
    assert_eq!(content, "original [Image #1]");
    assert_eq!(runtime.surface.pending_submissions.len(), 1);
}

// ---- rb.opt.ui.timing -------------------------------------------------------

fn set_timing(runtime: &TuiRuntime, edit: impl FnOnce(&mut crate::lua::UiTiming)) {
    edit(&mut runtime.lua.registries.options.lock().unwrap().timing);
}

#[tokio::test]
async fn the_second_ctrl_c_window_follows_the_timing_option() {
    let window = Duration::from_millis(600);
    let (_dir, mut runtime, _rx) = make_runtime().await;
    set_timing(&runtime, |t| t.cancel_double_press = window);
    let before = Instant::now();
    assert!(matches!(
        runtime.handle_cancel_or_exit().await.unwrap(),
        LoopControl::Continue
    ));
    let deadline = runtime.cancel_deadline.expect("a deadline");
    assert!(deadline >= before + window && deadline <= Instant::now() + window);
    // Inside the window the second press exits.
    assert!(matches!(
        runtime.handle_cancel_or_exit().await.unwrap(),
        LoopControl::Exit
    ));
    // Past the window it is a first press again.
    runtime.cancel_deadline = Some(Instant::now() - Duration::from_millis(1));
    assert!(matches!(
        runtime.handle_cancel_or_exit().await.unwrap(),
        LoopControl::Continue
    ));
}

#[tokio::test]
async fn the_approval_quiet_gap_follows_the_timing_option() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.surface.mode = "normal".into();
    set_timing(&runtime, |t| {
        t.approval_quiet = Duration::from_millis(3_000)
    });
    runtime
        .handle_server_event(ServerEvent::BatchApprovalRequested {
            session_id: "s-1".into(),
            items: vec![shell_item("ap-1")],
            held_allow: vec![],
        })
        .await
        .unwrap();
    // A key 1s after the card came up is still inside the 3s gap, which the
    // default 400ms gap would have let through.
    let mut quiet = runtime.surface.approval_quiet;
    assert!(!quiet.admit(Instant::now() + Duration::from_secs(1)));
    let mut quiet = runtime.surface.approval_quiet;
    assert!(quiet.admit(Instant::now() + Duration::from_secs(4)));
}

#[tokio::test]
async fn the_cursor_blink_period_follows_the_timing_option() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.start_instant = Instant::now() - Duration::from_millis(700);
    // 700ms into a 500ms period is the off half.
    assert!(!runtime.cursor_on());
    set_timing(&runtime, |t| {
        t.cursor_blink = Some(Duration::from_millis(1_000))
    });
    assert!(
        runtime.cursor_on(),
        "700ms is the first half of a 1s period"
    );
    set_timing(&runtime, |t| t.cursor_blink = None);
    assert!(
        runtime.cursor_on(),
        "a blink that is off keeps the cursor on"
    );
    runtime.start_instant = Instant::now() - Duration::from_millis(1_700);
    assert!(runtime.cursor_on());
}

#[tokio::test]
async fn the_spinner_frame_is_the_clocks_and_reaches_the_state_table() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    // No pace in the panel ctx anymore: the clock puts the frame in the
    // state table, one value for every spinner.
    let frame_ctx = runtime.build_panel_frame_ctx(true).unwrap();
    let ctx = runtime.panel_ctx("transcript", Rect::new(0, 0, 10, 10), &frame_ctx);
    assert!(ctx.get("spinner_ms").is_none());
    runtime.snapshot.serialized();
    // One read of the clock: the frame advances with wall time, so a second
    // read for the comparison could land on the next frame.
    let frame = runtime.spinner_frame();
    let state = runtime
        .lua
        .snapshot_to_value(&runtime.snapshot, &frame)
        .unwrap();
    let spinner_of = |state: &mlua::Value| -> String {
        let mlua::Value::Table(state) = state else {
            panic!("state is not a table");
        };
        let mlua::Value::Table(ui) = state.get::<mlua::Value>("ui").unwrap() else {
            panic!("no ui state");
        };
        ui.get::<String>("spinner").unwrap()
    };
    assert_eq!(spinner_of(&state), frame);
    // The option changes the clock, and the next conversion — a cache hit,
    // the snapshot did not change — carries the new frame.
    runtime
        .lua
        .registries
        .options
        .lock()
        .unwrap()
        .spinner
        .set_options(&["x".to_string()], 100);
    let state = runtime
        .lua
        .snapshot_to_value(&runtime.snapshot, &runtime.spinner_frame())
        .unwrap();
    assert_eq!(spinner_of(&state), "x");
    let _ = &mut runtime;
}

fn project_of(name: &str, source: &str) -> rb_schema::plugin::ProjectConfig {
    rb_schema::plugin::ProjectConfig {
        root: format!("/projects/{name}"),
        trusted: true,
        files: [(
            format!("/projects/{name}/.rustbucket/init.lua"),
            source.to_string(),
        )]
        .into(),
    }
}

fn project_ran(runtime: &TuiRuntime) -> Option<String> {
    runtime
        .lua
        .raw()
        .globals()
        .get::<Option<String>>("project_ran")
        .unwrap()
}

async fn daemon_runtime() -> (tempfile::TempDir, TuiRuntime) {
    let (dir, mut runtime, _rx) = make_runtime().await;
    let base: Vec<_> = runtime.ui_plugins.iter().map(|p| p.info.clone()).collect();
    runtime.ui_build = crate::lua::UiBuild {
        infos: base.clone(),
        project: None,
        authority: crate::lua::SetAuthority::Daemon,
    };
    runtime.snapshot.plugin_set = base;
    (dir, runtime)
}

/// `rustbucket attach` subscribes, and `Subscribed` carries the session's plugins and
/// project config as `AttachAccepted` does, so the UI builds the layers of
/// the session it attached to.
#[tokio::test]
async fn a_subscription_builds_the_sessions_project_layer() {
    let (_dir, mut runtime) = daemon_runtime().await;
    let plugins = runtime.snapshot.plugin_set.clone();
    runtime
        .handle_server_event(ServerEvent::Subscribed {
            earlier: 0,
            session_id: "s-attached".into(),
            permission_mode: None,
            mode_stamp: None,
            is_input_owner: false,
            provider: None,
            model: None,
            reasoning_effort: None,
            replayed: false,
            last_seq: 1,
            plugins: Some(plugins),
            project: Some(project_of("a", "project_ran = 'a'")),
            transcript: Vec::new(),
        })
        .await
        .unwrap();
    assert_eq!(project_ran(&runtime).as_deref(), Some("a"));
}

/// `/new` waits for the new session's open, not for any event of the one
/// on show.
#[tokio::test]
async fn a_new_session_waits_for_its_own_open() {
    let (link, mut daemon) = memory_link(TEST_BUILD);
    let mut runtime = make_runtime_with_client(link);
    knows_a_model(&mut runtime);
    runtime.snapshot.session_id = Some("s-old".into());
    let responder = tokio::spawn(async move {
        let (id, request) = next_request(&mut daemon).await.expect("the open request");
        assert!(matches!(request, ClientRequest::OpenSession { .. }));
        // An event of the old session comes first.
        daemon.reply(
            id,
            vec![
                ServerEvent::AssistantMessageStart,
                ServerEvent::SessionOpened {
                    earlier: 0,
                    session_id: "s-new".into(),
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
                },
            ],
        );
        // The old session is let go afterwards; answer whatever follows.
        while let Some((id, _)) = next_request(&mut daemon).await {
            daemon.reply(id, Vec::new());
        }
    });
    runtime.open_new_session().await.unwrap();
    assert_eq!(runtime.snapshot.session_id.as_deref(), Some("s-new"));
    drop(runtime);
    let _ = responder.await;
}

#[tokio::test]
async fn a_switch_from_a_project_to_a_plain_session_leaves_no_project_layer() {
    let (_dir, mut runtime) = daemon_runtime().await;
    runtime.snapshot.project_config = Some(project_of("a", "project_ran = 'a'"));
    runtime.sync_ui_plugins().unwrap();
    assert_eq!(project_ran(&runtime).as_deref(), Some("a"));
    runtime.snapshot.project_config = None;
    runtime.sync_ui_plugins().unwrap();
    assert_eq!(project_ran(&runtime), None);
    assert!(runtime.ui_build.project.is_none());
}

#[tokio::test]
async fn a_switch_to_a_session_whose_project_file_errors_adopts_it_with_a_diagnostic() {
    let (_dir, mut runtime) = daemon_runtime().await;
    runtime.snapshot.project_config = Some(project_of("a", "project_ran = 'a'"));
    runtime.sync_ui_plugins().unwrap();
    assert_eq!(project_ran(&runtime).as_deref(), Some("a"));
    // The new session's project has a file that fails on its second line.
    runtime.snapshot.session_id = Some("s-new".to_string());
    runtime.snapshot.project_config =
        Some(project_of("b", "project_ran = 'b'\nerror('project boom')"));
    runtime
        .sync_ui_plugins()
        .expect("a file error is a diagnostic, not a failed build");
    assert_eq!(runtime.snapshot.session_id.as_deref(), Some("s-new"));
    assert_eq!(
        project_ran(&runtime).as_deref(),
        Some("b"),
        "the lines before the error ran, under the new session"
    );
    assert!(runtime.diagnostics.all().iter().any(|d| {
        d.severity == UiDiagnosticSeverity::Error && d.message.contains("project boom")
    }));
}

#[tokio::test]
async fn a_session_opens_with_its_project_and_plugins_whatever_the_users_file_does() {
    let (_dir, mut runtime) = daemon_runtime().await;
    let cfg = tempfile::tempdir().unwrap();
    std::fs::write(cfg.path().join("init.lua"), "error('user file is broken')").unwrap();
    runtime.config_dir = cfg.path().to_path_buf();
    let mut set: Vec<_> = runtime.ui_plugins.iter().map(|p| p.info.clone()).collect();
    let (dev, _dev_dir) = session_ui_plugin("dev_panel");
    set.push(dev);
    runtime.snapshot.plugin_set = set;
    runtime.snapshot.project_config = Some(project_of("b", "project_ran = 'b'"));
    runtime.sync_ui_plugins().unwrap();
    assert_eq!(
        project_ran(&runtime).as_deref(),
        Some("b"),
        "its project loads"
    );
    assert!(has_panel(&runtime, "dev_panel"), "its plugin loads");
    assert!(
        runtime
            .diagnostics
            .all()
            .iter()
            .any(|d| d.message.contains("user file is broken")),
        "and the broken file is a diagnostic"
    );
}

#[tokio::test]
async fn a_session_with_a_failing_plugin_still_opens_with_its_project() {
    let (_dir, mut runtime) = daemon_runtime().await;
    let mut set: Vec<_> = runtime.ui_plugins.iter().map(|p| p.info.clone()).collect();
    let (dev, dev_dir) = session_ui_plugin("dev_panel");
    std::fs::write(dev_dir.path().join("ui/b.lua"), "error('plugin boom')").unwrap();
    set.push(dev);
    runtime.snapshot.plugin_set = set;
    runtime.snapshot.project_config = Some(project_of("b", "project_ran = 'b'"));
    runtime.sync_ui_plugins().unwrap();
    assert_eq!(project_ran(&runtime).as_deref(), Some("b"));
    assert!(
        runtime
            .diagnostics
            .all()
            .iter()
            .any(|d| d.message.contains("plugin boom")),
        "the plugin's error is a diagnostic"
    );
}

#[tokio::test]
async fn sessions_of_one_project_with_other_plugin_sets_each_get_their_own() {
    let (_dir, mut runtime) = daemon_runtime().await;
    let base = runtime.snapshot.plugin_set.clone();
    runtime.snapshot.project_config = Some(project_of("a", "project_ran = 'a'"));
    let mut with_dev = base.clone();
    let (dev, _dev_dir) = session_ui_plugin("dev_panel");
    with_dev.push(dev);
    runtime.snapshot.plugin_set = with_dev;
    runtime.sync_ui_plugins().unwrap();
    assert!(has_panel(&runtime, "dev_panel"));
    // Same project, the plugin gone: the UI follows.
    runtime.snapshot.plugin_set = base;
    runtime.sync_ui_plugins().unwrap();
    assert!(!has_panel(&runtime, "dev_panel"));
    assert_eq!(project_ran(&runtime).as_deref(), Some("a"));
}

#[tokio::test]
async fn a_vm_that_cannot_be_built_on_a_switch_ends_the_client_with_an_error() {
    let (_dir, mut runtime) = daemon_runtime().await;
    runtime.snapshot.project_config = Some(project_of("a", "project_ran = 'a'"));
    super::helpers::FAIL_BUILD.with(|fail| fail.set(true));
    let outcome = runtime.sync_ui_plugins();
    super::helpers::FAIL_BUILD.with(|fail| fail.set(false));
    let error = outcome.expect_err("a switch whose UI cannot be built fails");
    assert!(error.to_string().contains("UI config failed"), "{error:#}");
    assert_eq!(project_ran(&runtime), None, "no host is built in its place");
}

/// A daemon that answers an open with an unrelated `Error` and then the real
/// `SessionOpened`, and records what it was asked.
fn errors_then_opens(
    mut daemon: MemoryDaemon,
    opened: &'static str,
) -> std::sync::Arc<std::sync::Mutex<Vec<ClientRequest>>> {
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let record = seen.clone();
    tokio::spawn(async move {
        while let Some((id, request)) = next_request(&mut daemon).await {
            let open = matches!(request, ClientRequest::OpenSession { .. });
            record.lock().unwrap().push(request);
            if open {
                daemon.reply(
                    id,
                    vec![
                        ServerEvent::Error {
                            message: "a notice that is not the answer to the open".into(),
                            code: None,
                        },
                        ServerEvent::SessionOpened {
                            earlier: 0,
                            session_id: opened.into(),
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
                        },
                    ],
                );
            }
        }
    });
    seen
}

/// A daemon that opens the session each `OpenSession` asks for (`new-N` for
/// a new one) and records the requests.
fn opens_what_is_asked(
    mut daemon: MemoryDaemon,
) -> std::sync::Arc<std::sync::Mutex<Vec<ClientRequest>>> {
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let record = seen.clone();
    tokio::spawn(async move {
        while let Some((id, request)) = next_request(&mut daemon).await {
            let opened = match &request {
                ClientRequest::OpenSession { resume, .. } => {
                    Some(resume.clone().unwrap_or_else(|| "new-session".into()))
                }
                _ => None,
            };
            record.lock().unwrap().push(request);
            if let Some(session_id) = opened {
                daemon.reply(
                    id,
                    vec![ServerEvent::SessionOpened {
                        earlier: 0,
                        session_id,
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
            }
        }
    });
    seen
}

fn opens_of(seen: &std::sync::Mutex<Vec<ClientRequest>>) -> Vec<(bool, bool)> {
    seen.lock()
        .unwrap()
        .iter()
        .filter_map(|request| match request {
            ClientRequest::OpenSession {
                dangerous, unlock, ..
            } => Some((*dangerous, *unlock)),
            _ => None,
        })
        .collect()
}

/// The launch's unlock covers the session it opened. A new session, a session
/// picked from the list and one the view moves to after an unrelated error
/// are not covered; the same session picked again is, and is not forced into
/// the mode it was in.
#[tokio::test]
async fn the_unlock_covers_only_the_session_it_was_made_for() {
    let (link, daemon) = memory_link(TEST_BUILD);
    let seen = opens_what_is_asked(daemon);
    let mut runtime = make_runtime_with_client(link);
    knows_a_model(&mut runtime);
    runtime.unlock = true;

    // The same session again: the unlock goes with it, the mode does not.
    runtime.switch_session("s-1".into(), false).await.unwrap();
    assert!(runtime.unlock);
    assert_eq!(opens_of(&seen), [(false, true)]);

    runtime.open_new_session().await.unwrap();
    assert!(!runtime.unlock, "/new leaves the covered session");
    assert_eq!(opens_of(&seen)[1], (false, false));

    runtime.unlock = true;
    runtime.switch_session("s-7".into(), false).await.unwrap();
    assert!(!runtime.unlock, "another session is not covered");
    assert_eq!(opens_of(&seen)[2], (false, false));
}

#[tokio::test]
async fn a_switch_noticed_after_an_unrelated_error_drops_the_unlock_too() {
    let (link, daemon) = memory_link(TEST_BUILD);
    let _seen = errors_then_opens(daemon, "s-2");
    let mut runtime = make_runtime_with_client(link);
    knows_a_model(&mut runtime);
    runtime.unlock = true;

    runtime.open_new_session().await.unwrap();
    let opened = runtime.client.next_event().await.expect("the real open");
    runtime.handle_server_event(opened).await.unwrap();

    assert_eq!(runtime.snapshot.session_id.as_deref(), Some("s-2"));
    assert!(!runtime.unlock, "the next reconnect must not unlock s-2");
}

/// `--resume --dangerous` with the picker open: the placeholder session gets
/// nothing, and the session picked from that picker is the one the flag is
/// for. Any other switch is not, however long after.
#[tokio::test]
async fn the_launch_flag_is_for_the_session_picked_from_the_startup_picker_only() {
    let (link, daemon) = memory_link(TEST_BUILD);
    let seen = opens_what_is_asked(daemon);
    let mut runtime = make_runtime_with_client(link);
    knows_a_model(&mut runtime);

    // The pick was made: the session opens in the mode and is unlocked.
    runtime.launch_wait = LaunchWait::Picked;
    runtime.resume_session("s-9".into()).await.unwrap();
    assert_eq!(opens_of(&seen), [(true, false)]);
    assert!(runtime.unlock, "the picked session is the launch's");
    assert_eq!(runtime.launch_wait, LaunchWait::None);

    // A later pick is not.
    runtime.resume_session("s-8".into()).await.unwrap();
    assert_eq!(opens_of(&seen)[1], (false, false));
    assert!(!runtime.unlock);
}

/// The startup picker still open, or dismissed: a fork, a plan hand-off, a
/// finished child or a later `/resume` opens without the flag.
#[tokio::test]
async fn a_switch_that_is_not_the_startup_pick_never_carries_the_launch_flag() {
    let (link, daemon) = memory_link(TEST_BUILD);
    let seen = opens_what_is_asked(daemon);
    let mut runtime = make_runtime_with_client(link);
    knows_a_model(&mut runtime);

    // Waiting on the picker: a switch made by other means (a plan hand-off,
    // a fork) is no pick, and it ends the wait.
    runtime.launch_wait = LaunchWait::Picker(None);
    assert!(runtime.switch_session("s-9".into(), false).await.unwrap());
    assert_eq!(opens_of(&seen), [(false, false)]);
    assert_eq!(runtime.launch_wait, LaunchWait::None);

    // Nothing waits any more: a later `/resume` is just a resume.
    runtime.resume_session("s-8".into()).await.unwrap();
    assert_eq!(opens_of(&seen)[1], (false, false));
    assert!(!runtime.unlock);
}

/// An `Error` that is not the answer to a `/new` ends its wait early. The
/// real `SessionOpened` then reaches the event loop, and the session that was
/// on show detaches there.
#[tokio::test]
async fn a_new_session_that_opens_after_an_unrelated_error_detaches_the_old_one() {
    let (link, daemon) = memory_link(TEST_BUILD);
    let seen = errors_then_opens(daemon, "s-2");
    let mut runtime = make_runtime_with_client(link);
    knows_a_model(&mut runtime);
    queue(&mut runtime, &["/compact"]);

    runtime.open_new_session().await.unwrap();
    assert_eq!(
        runtime.surface.abandoned_open.as_deref(),
        Some("s-1"),
        "the wait ended on the error"
    );
    let opened = runtime.client.next_event().await.expect("the real open");
    runtime.handle_server_event(opened).await.unwrap();

    assert_eq!(runtime.snapshot.session_id.as_deref(), Some("s-2"));
    assert!(runtime.surface.abandoned_open.is_none());
    assert_eq!(
        runtime.surface.input.text, "/compact",
        "the queue returned to the input, as a normal switch does"
    );
    assert_eq!(runtime.surface.mode, "insert");
    assert!(runtime.surface.modal_stack.is_empty());
    tokio::task::yield_now().await;
    assert!(
        seen.lock().unwrap().iter().any(
            |r| matches!(r, ClientRequest::DetachSession { session_id } if session_id == "s-1")
        ),
        "the old session detached: {:?}",
        seen.lock().unwrap()
    );
}

/// The same for a resume.
#[tokio::test]
async fn a_resume_that_opens_after_an_unrelated_error_detaches_the_old_one() {
    let (link, daemon) = memory_link(TEST_BUILD);
    let seen = errors_then_opens(daemon, "s-2");
    let mut runtime = make_runtime_with_client(link);

    assert!(!runtime.switch_session("s-2".into(), false).await.unwrap());
    let opened = runtime.client.next_event().await.expect("the real open");
    runtime.handle_server_event(opened).await.unwrap();

    assert_eq!(runtime.snapshot.session_id.as_deref(), Some("s-2"));
    tokio::task::yield_now().await;
    assert!(
        seen.lock().unwrap().iter().any(
            |r| matches!(r, ClientRequest::DetachSession { session_id } if session_id == "s-1")
        ),
        "the old session detached: {:?}",
        seen.lock().unwrap()
    );
}

/// A daemon that says `status` of the session on show when asked, opens the
/// session each `OpenSession` asks for (`new-session` for a new one), answers
/// the rest with nothing, and records every request but the status.
fn opens_with_status(
    mut daemon: MemoryDaemon,
    status: ServerEvent,
) -> std::sync::Arc<std::sync::Mutex<Vec<ClientRequest>>> {
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let record = seen.clone();
    tokio::spawn(async move {
        while let Some((id, request)) = daemon.next_request().await {
            if matches!(request, ClientRequest::GetSessionStatus { .. }) {
                daemon.reply(id, vec![status.clone()]);
                continue;
            }
            let opened = match &request {
                ClientRequest::OpenSession { resume, .. } => {
                    Some(resume.clone().unwrap_or_else(|| "new-session".into()))
                }
                _ => None,
            };
            record.lock().unwrap().push(request);
            match opened {
                Some(session_id) => daemon.reply(
                    id,
                    vec![ServerEvent::SessionOpened {
                        earlier: 0,
                        session_id,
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
                ),
                None => daemon.reply(id, Vec::new()),
            }
        }
    });
    seen
}

fn opens(seen: &std::sync::Mutex<Vec<ClientRequest>>) -> usize {
    seen.lock()
        .unwrap()
        .iter()
        .filter(|request| matches!(request, ClientRequest::OpenSession { .. }))
        .count()
}

/// How a switch goes, by what the daemon says of the session on show. A
/// session lives while a client holds it, so leaving one this client alone
/// holds ends it: a running turn refuses the switch, other work asks first,
/// and nothing running, or another client holding it, lets it go at once.
#[tokio::test]
async fn a_switch_away_from_a_session_waits_on_what_leaving_it_ends() {
    let agents = rb_ipc::SessionWork {
        agents: 2,
        ..Default::default()
    };
    // (clients, turn, work, opens at once, is asked, refused)
    let cases = [
        (1, false, Default::default(), true, false, false),
        (2, true, agents, true, false, false),
        (1, true, Default::default(), false, false, true),
        (1, false, agents, false, true, false),
    ];
    for (clients, turn, work, goes, asked, refused) in cases {
        for new in [false, true] {
            let (link, daemon) = memory_link(TEST_BUILD);
            let seen = opens_with_status(daemon, session_status("s-1", clients, turn, work));
            let mut runtime = make_runtime_with_client(link);
            knows_a_model(&mut runtime);
            runtime.snapshot.session_id = Some("s-1".into());
            if new {
                runtime.open_new_session().await.unwrap();
            } else {
                runtime.resume_session("s-2".into()).await.unwrap();
            }
            let case = format!("clients={clients} turn={turn} work={work:?} new={new}");
            assert_eq!(opens(&seen) == 1, goes, "{case}");
            assert_eq!(runtime.leave.pending.is_some(), asked, "{case}");
            assert_eq!(
                last_notice(&runtime).contains("A turn is running"),
                refused,
                "{case}: {}",
                last_notice(&runtime)
            );
            if !goes {
                assert_eq!(runtime.snapshot.session_id.as_deref(), Some("s-1"));
            }
        }
    }
}

/// Asked before leaving a session that has work running, a yes leaves, and
/// any other answer stays. The question names what stops.
#[tokio::test]
async fn leaving_a_busy_session_goes_on_a_yes_only() {
    for yes in [true, false] {
        let (link, daemon) = memory_link(TEST_BUILD);
        let work = rb_ipc::SessionWork {
            agents: 1,
            monitors: 2,
            ..Default::default()
        };
        let seen = opens_with_status(daemon, session_status("s-1", 1, false, work));
        let mut runtime = make_runtime_with_client(link);
        runtime.snapshot.session_id = Some("s-1".into());
        runtime.resume_session("s-2".into()).await.unwrap();

        let mut terminal = ratatui::Terminal::new(TestBackend::new(120, 36)).unwrap();
        terminal.draw(|frame| runtime.draw(frame).unwrap()).unwrap();
        let rendered = screen_rows(&terminal).join("\n");
        assert!(rendered.contains("Leave this session"), "{rendered}");
        assert!(
            rendered.contains("Leaving stops its 1 agent and 2 monitors."),
            "{rendered}"
        );

        let answer = if yes { 'l' } else { 's' };
        runtime
            .handle_key(make_key(KeyCode::Char(answer), KeyModifiers::NONE))
            .await
            .unwrap();
        let session = if yes { "s-2" } else { "s-1" };
        assert_eq!(runtime.snapshot.session_id.as_deref(), Some(session));
        assert_eq!(opens(&seen), usize::from(yes));
        assert!(runtime.leave.pending.is_none());
    }
}

/// A plan approved for a fresh session ends the planning turn: the turn
/// that still runs does not hold the switch to the new session.
#[tokio::test]
async fn a_plan_handoff_is_not_held_by_the_planning_turn() {
    let (link, daemon) = memory_link(TEST_BUILD);
    let seen = opens_with_status(daemon, session_status("s-1", 1, true, Default::default()));
    let mut runtime = make_runtime_with_client(link);
    runtime.snapshot.session_id = Some("s-1".into());
    runtime.surface.turns.awaiting_plan_handoff = Some("s-1".into());
    runtime
        .handle_server_event(ServerEvent::PlanHandoff {
            source_session_id: "s-1".into(),
            session_id: "s-fresh".into(),
            prompt: "the plan".into(),
        })
        .await
        .unwrap();
    assert_eq!(runtime.snapshot.session_id.as_deref(), Some("s-fresh"));
    assert_eq!(opens(&seen), 1);
}

/// A child that finishes while its view is up keeps the view: its final
/// messages stay on screen and the parent's own events go on reducing
/// behind it. The keys stay the user's: typing edits the box, Enter sends
/// the message as a resume, a double Ctrl-C leads back instead of quitting,
/// and so does Esc. A finished child never traps the user in its view.
#[tokio::test]
async fn a_child_that_finishes_in_its_view_never_traps_the_keys() {
    use rb_ipc::TranscriptMessage;
    let (_dir, mut runtime, log) = make_runtime_logging().await;
    runtime.surface.mode = "insert".into();
    runtime
        .snapshot
        .runs
        .by_id
        .insert("child".into(), serde_json::json!({"status":"running"}));
    runtime
        .apply_command_result(CommandResult::UiAction("agent.observe.child".into()))
        .await
        .unwrap();
    let observer = runtime
        .snapshot
        .observation
        .as_ref()
        .expect("the child's view")
        .observer_id
        .clone();
    let scoped = |initial, events, ended| ServerEvent::ChildObservation {
        observer_id: observer.clone(),
        parent_session_id: "s-1".into(),
        child_session_id: "child".into(),
        snapshot: initial,
        events,
        ended,
        earlier: 0,
    };
    runtime
        .handle_server_event(scoped(
            true,
            vec![ServerEvent::MessageAdded {
                message: TranscriptMessage::user_text("child task"),
            }],
            false,
        ))
        .await
        .unwrap();
    // The child's last words, its end, and the parent hearing of it.
    let last = TranscriptMessage::new(
        rb_ipc::Role::Assistant,
        vec![rb_ipc::ContentBlock::Text {
            text: "child final answer".into(),
        }],
    );
    runtime
        .handle_server_event(scoped(
            false,
            vec![
                ServerEvent::AssistantMessageStart,
                ServerEvent::AssistantMessageFinished { message: last },
            ],
            false,
        ))
        .await
        .unwrap();
    runtime
        .handle_server_event(scoped(false, Vec::new(), true))
        .await
        .unwrap();
    runtime
        .handle_server_event(ServerEvent::RunList { runs: Vec::new() })
        .await
        .unwrap();
    runtime
        .handle_server_event(ServerEvent::MessageAdded {
            message: TranscriptMessage::user_text("the parent hears the child finished"),
        })
        .await
        .unwrap();
    runtime
        .handle_server_event(ServerEvent::TurnReady {
            session_id: "s-1".into(),
        })
        .await
        .unwrap();

    assert!(
        runtime
            .snapshot
            .observation
            .as_ref()
            .is_some_and(|o| o.ended)
    );
    let mut terminal = ratatui::Terminal::new(TestBackend::new(120, 36)).unwrap();
    terminal.draw(|frame| runtime.draw(frame).unwrap()).unwrap();
    let rendered = screen_rows(&terminal).join("\n");
    assert!(rendered.contains("child final answer"), "{rendered}");

    // The box takes what is typed, and Enter sends it: the child finished,
    // so the message resumes it.
    type_on_card(&mut runtime, "hi").await;
    assert_eq!(runtime.surface.input.text, "hi");
    runtime
        .handle_key(make_key(KeyCode::Enter, KeyModifiers::NONE))
        .await
        .unwrap();
    assert!(runtime.surface.input.text.is_empty());
    assert!(runtime.snapshot.observation.is_some(), "still on the child");
    let requests = sent(&log).await;
    assert!(
        matches!(
            requests.as_slice(),
            [
                ClientRequest::WatchChild { .. },
                ClientRequest::SubmitInput { session_id, content, .. },
            ] if session_id == "child" && content == "hi"
        ),
        "{requests:?}"
    );

    // Ctrl-C on a child that does not run never quits: a double press goes
    // up a level, here to the parent.
    let ctrl_c = make_key(KeyCode::Char('c'), KeyModifiers::CONTROL);
    let control = runtime.handle_key(ctrl_c).await.unwrap();
    assert_eq!(control, LoopControl::Continue);
    assert!(runtime.snapshot.observation.is_some());
    let control = runtime.handle_key(ctrl_c).await.unwrap();
    assert_eq!(
        control,
        LoopControl::Continue,
        "never quits from a child's view"
    );
    assert!(runtime.snapshot.observation.is_none());
    runtime
        .snapshot
        .runs
        .by_id
        .insert("child".into(), serde_json::json!({"status":"succeeded"}));
    runtime
        .apply_command_result(CommandResult::UiAction("agent.open.child".into()))
        .await
        .unwrap();
    assert!(runtime.snapshot.observation.is_some());

    // Esc is the way back, to the parent and all it heard meanwhile.
    runtime
        .handle_key(make_key(KeyCode::Esc, KeyModifiers::NONE))
        .await
        .unwrap();
    assert!(runtime.snapshot.observation.is_none());
    assert!(runtime.snapshot.transcript.messages.iter().any(|m| {
        m.content.iter().any(|block| {
            matches!(block, rb_ipc::ContentBlock::Text { text } if text == "the parent hears the child finished")
        })
    }));
}

/// Opening a finished child from the agent list is a view inside the
/// parent's session, never a move away from it: while the parent's turn runs
/// it opens at once, with no question, shows the saved transcript, and Esc
/// comes back with the parent still attached. Only the watch goes out.
#[tokio::test]
async fn a_finished_child_opens_as_a_view_while_the_parents_turn_runs() {
    use rb_ipc::TranscriptMessage;
    let (_dir, mut runtime, log) = make_runtime_logging().await;
    runtime.surface.mode = "insert".into();
    simulate_turn_in_progress(&mut runtime);
    runtime
        .snapshot
        .runs
        .by_id
        .insert("child".into(), serde_json::json!({"status":"succeeded"}));
    runtime
        .apply_command_result(CommandResult::UiAction("agent.open.child".into()))
        .await
        .unwrap();
    let observer = runtime
        .snapshot
        .observation
        .as_ref()
        .expect("the finished child's view")
        .observer_id
        .clone();
    assert!(runtime.leave.pending.is_none(), "nothing asked");
    runtime
        .handle_server_event(ServerEvent::ChildObservation {
            observer_id: observer,
            parent_session_id: "s-1".into(),
            child_session_id: "child".into(),
            snapshot: true,
            events: vec![ServerEvent::MessageAdded {
                message: TranscriptMessage::user_text("saved child words"),
            }],
            ended: true,
            earlier: 1,
        })
        .await
        .unwrap();
    let mut terminal = ratatui::Terminal::new(TestBackend::new(120, 36)).unwrap();
    terminal.draw(|frame| runtime.draw(frame).unwrap()).unwrap();
    let rendered = screen_rows(&terminal).join("\n");
    assert!(rendered.contains("saved child words"), "{rendered}");

    // What comes before the saved tail pages in as the main transcript's
    // does, into the child's view.
    let parent_messages = runtime.snapshot.transcript.messages.clone();
    let first = runtime
        .snapshot
        .observation
        .as_ref()
        .unwrap()
        .view
        .transcript
        .messages[0]
        .id
        .clone();
    runtime.lua_ui.earlier.wanted = true;
    runtime.load_earlier().await;
    runtime
        .handle_server_event(ServerEvent::TranscriptPage {
            session_id: "child".into(),
            before: first.clone(),
            messages: vec![TranscriptMessage::user_text("the child's first words")],
            earlier: 0,
            missing: false,
        })
        .await
        .unwrap();
    let view = &runtime
        .snapshot
        .observation
        .as_ref()
        .unwrap()
        .view
        .transcript;
    assert_eq!(view.earlier, 0);
    assert_eq!(view.messages.len(), 2);
    assert_eq!(runtime.snapshot.transcript.messages, parent_messages);
    // Typing edits the box and sends nothing until Enter.
    runtime
        .handle_key(make_key(KeyCode::Char('a'), KeyModifiers::NONE))
        .await
        .unwrap();
    assert_eq!(runtime.surface.input.text, "a");

    runtime
        .apply_command_result(CommandResult::UiAction("agent.back".into()))
        .await
        .unwrap();
    assert!(runtime.snapshot.observation.is_none());
    assert_eq!(runtime.snapshot.session_id.as_deref(), Some("s-1"));
    let requests = sent(&log).await;
    assert!(
        matches!(
            requests.as_slice(),
            [
                ClientRequest::WatchChild { child_session_id, .. },
                ClientRequest::LoadTranscript { session_id, before, .. },
                ClientRequest::UnwatchChild { .. },
            ] if child_session_id == "child" && session_id == "child" && *before == first
        ),
        "no detach, open or status: {requests:?}"
    );
}

/// A daemon that answers the status of the session on show with each of
/// `statuses` in turn (the last one from then on), opens what is asked, and
/// records the rest.
fn opens_with_statuses(
    mut daemon: MemoryDaemon,
    statuses: Vec<ServerEvent>,
) -> std::sync::Arc<std::sync::Mutex<Vec<ClientRequest>>> {
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let record = seen.clone();
    tokio::spawn(async move {
        let mut statuses = std::collections::VecDeque::from(statuses);
        while let Some((id, request)) = daemon.next_request().await {
            if matches!(request, ClientRequest::GetSessionStatus { .. }) {
                let status = if statuses.len() > 1 {
                    statuses.pop_front().unwrap()
                } else {
                    statuses[0].clone()
                };
                daemon.reply(id, vec![status]);
                continue;
            }
            let opened = match &request {
                ClientRequest::OpenSession { resume, .. } => resume.clone(),
                _ => None,
            };
            record.lock().unwrap().push(request);
            match opened {
                Some(session_id) => daemon.reply(
                    id,
                    vec![ServerEvent::SessionOpened {
                        earlier: 0,
                        session_id,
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
                ),
                None => daemon.reply(id, Vec::new()),
            }
        }
    });
    seen
}

/// A yes to leaving is checked again against the daemon: a turn that
/// started while the question was up refuses the switch, and work past what
/// the question named asks again. A paused approval counts as a turn.
#[tokio::test]
async fn a_yes_to_leaving_is_checked_again() {
    let one = rb_ipc::SessionWork {
        agents: 1,
        ..Default::default()
    };
    let more = rb_ipc::SessionWork {
        agents: 3,
        ..Default::default()
    };
    // (status after the yes, opens, asked again, refused)
    let cases = [
        (session_status("s-1", 1, true, one), false, false, true),
        (session_status("s-1", 1, false, more), false, true, false),
        (session_status("s-1", 1, false, one), true, false, false),
    ];
    for (after, opens_it, asked_again, refused) in cases {
        let (link, daemon) = memory_link(TEST_BUILD);
        let seen = opens_with_statuses(daemon, vec![session_status("s-1", 1, false, one), after]);
        let mut runtime = make_runtime_with_client(link);
        runtime.snapshot.session_id = Some("s-1".into());
        runtime.resume_session("s-2".into()).await.unwrap();
        assert!(runtime.leave.pending.is_some());
        runtime
            .apply_command_result(CommandResult::UiAction("session.leave".into()))
            .await
            .unwrap();
        assert_eq!(opens(&seen) == 1, opens_it);
        assert_eq!(runtime.leave.pending.is_some(), asked_again);
        assert_eq!(
            last_notice(&runtime).contains("A turn is running"),
            refused,
            "{}",
            last_notice(&runtime)
        );
    }
}
