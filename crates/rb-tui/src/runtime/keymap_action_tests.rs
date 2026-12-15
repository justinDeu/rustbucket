//! The keys that leave, cancel or do nothing resolve through the keymap.

use super::tests::make_runtime;
use super::*;

fn press(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
    KeyEvent::new(code, modifiers)
}

fn ctrl(c: char) -> KeyEvent {
    press(KeyCode::Char(c), KeyModifiers::CONTROL)
}

/// Run a chunk of Lua against the runtime's UI VM, as an init.lua callback would.
fn lua(runtime: &TuiRuntime, chunk: &str) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rebind.lua");
    std::fs::write(&path, chunk).unwrap();
    runtime.lua.run_test_file(&path).expect(chunk);
}

fn exited(control: LoopControl) -> bool {
    matches!(control, LoopControl::Exit)
}

#[tokio::test]
async fn ctrl_c_clears_the_input_then_asks_twice_to_exit() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.surface.mode = "insert".into();
    runtime.surface.input.text = "draft".into();
    runtime.surface.input.cursor = 5;
    assert!(!exited(runtime.handle_key(ctrl('c')).await.unwrap()));
    assert!(runtime.surface.input.text.is_empty());
    assert!(runtime.cancel_deadline.is_none());
    assert!(!exited(runtime.handle_key(ctrl('c')).await.unwrap()));
    assert_eq!(runtime.snapshot.daemon.status, "Press Ctrl-C again to exit");
    assert!(exited(runtime.handle_key(ctrl('c')).await.unwrap()));
}

#[tokio::test]
async fn ctrl_c_works_in_every_mode_a_modal_handler_owns() {
    for mode in ["normal", "approval", "search", "codeblock"] {
        let (_dir, mut runtime, _rx) = make_runtime().await;
        runtime.surface.mode = mode.into();
        runtime.surface.input.text = "draft".into();
        runtime.surface.input.cursor = 5;
        // The approval quiet gap has not opened: Ctrl+C is exempt.
        runtime.surface.approval_quiet =
            crate::state::KeyQuiet::with_gap(Instant::now(), std::time::Duration::from_secs(60));
        runtime.handle_key(ctrl('c')).await.unwrap();
        assert!(runtime.surface.input.text.is_empty(), "{mode}");
    }
}

#[tokio::test]
async fn ctrl_c_closes_the_palette_before_it_clears_the_input() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.surface.input.text = "draft".into();
    runtime
        .dispatch_action(UiAction::CommandPalette)
        .await
        .unwrap();
    runtime.pump_ui_effects().await.unwrap();
    assert_eq!(
        runtime.lua_ui.windows.wins.len(),
        1,
        "the palette window is open"
    );
    runtime.handle_key(ctrl('c')).await.unwrap();
    runtime.pump_ui_effects().await.unwrap();
    assert_eq!(
        runtime.lua_ui.windows.wins.len(),
        0,
        "the palette window is closed"
    );
    assert_eq!(runtime.surface.input.text, "draft");
}

#[tokio::test]
async fn ctrl_c_rebinds_to_the_plain_cancel_without_clearing() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    lua(
        &runtime,
        r#"rb.ui.keymap.set("insert", "<C-c>", "cancel_or_exit")"#,
    );
    runtime.surface.mode = "insert".into();
    runtime.surface.input.text = "draft".into();
    runtime.handle_key(ctrl('c')).await.unwrap();
    assert_eq!(
        runtime.surface.input.text, "draft",
        "cancel_or_exit keeps the draft"
    );
    assert_eq!(runtime.snapshot.daemon.status, "Press Ctrl-C again to exit");
}

#[tokio::test]
async fn a_key_bound_to_quit_exits_ahead_of_a_modal_handler() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    lua(&runtime, r#"rb.ui.keymap.set("search", "<C-q>", "quit")"#);
    runtime.surface.mode = "search".into();
    assert!(exited(runtime.handle_key(ctrl('q')).await.unwrap()));
}

#[tokio::test]
async fn ctrl_z_is_swallowed_by_default_even_in_a_picker() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.surface.mode = "insert".into();
    lua(
        &runtime,
        r#"rb.ui.picker.open({
            id = "mention", title = "Files",
            items = { { label = "a.rs" } },
            on_select = function() end,
        })"#,
    );
    runtime.pump_ui_effects().await.unwrap();
    runtime.handle_key(ctrl('z')).await.unwrap();
    assert!(runtime.pending_editor.is_none());
    assert!(runtime.surface.input.text.is_empty());
    let picker = runtime.lua_ui.overlays.first().expect("picker open");
    assert_eq!(picker.query, "", "the picker's query did not take a z");
}

#[tokio::test]
async fn ctrl_z_rebinds_to_suspend() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    lua(
        &runtime,
        r#"rb.ui.keymap.set("insert", "<C-z>", "suspend")"#,
    );
    runtime.surface.mode = "insert".into();
    runtime.handle_key(ctrl('z')).await.unwrap();
    assert_eq!(runtime.pending_editor, Some(editor::EditorJob::Suspend));
}

#[test]
fn the_default_keymap_keeps_a_way_out_in_every_mode() {
    let host = crate::lua::UiLuaHost::new().unwrap();
    host.load_stdlib().unwrap();
    assert_eq!(host.exit_binding_warning(), None);
}

fn warnings(dir: &std::path::Path) -> Vec<String> {
    let sources = crate::lua::test_support::sources(dir);
    let loaded = build_lua_host(dir, &sources.bundled()).expect("the config loads");
    loaded
        .problems
        .iter()
        .filter(|p| p.message.starts_with("keymap: no key quits"))
        .map(|p| {
            assert!(!p.error, "a warning, not a load error");
            p.message.clone()
        })
        .collect()
}

fn init(dir: &std::path::Path, chunk: &str) {
    std::fs::write(dir.join("init.lua"), chunk).unwrap();
}

#[test]
fn a_config_that_unbinds_the_last_way_out_loads_with_a_warning() {
    let dir = tempfile::tempdir().unwrap();
    init(dir.path(), "rb.ui.keymap.unset('normal', '<C-c>')");
    let found = warnings(dir.path());
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].contains("in normal mode"), "{}", found[0]);
    assert!(found[0].contains("Ctrl+C still runs"), "{}", found[0]);

    // A different key bound to quit is enough.
    init(
        dir.path(),
        "rb.ui.keymap.unset('normal', '<C-c>') rb.ui.keymap.set('normal', 'Q', 'quit')",
    );
    assert!(warnings(dir.path()).is_empty());
}

#[test]
fn clearing_the_keymap_warns_for_the_modes_it_emptied() {
    let dir = tempfile::tempdir().unwrap();
    init(dir.path(), "rb.ui.keymap.clear()");
    let found = warnings(dir.path());
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(
        found[0].contains("insert, normal, approval mode"),
        "{}",
        found[0]
    );
    // search and codeblock keep their defaults through clear().
    assert!(
        !found[0].contains("search") && !found[0].contains("codeblock"),
        "{}",
        found[0]
    );

    // Naming a mode drops it, a modal mode included.
    init(dir.path(), "rb.ui.keymap.clear('search')");
    let found = warnings(dir.path());
    assert!(found[0].contains("in search mode"), "{}", found[0]);
}

#[test]
fn bindings_that_can_never_fire_are_not_a_way_out() {
    let dir = tempfile::tempdir().unwrap();
    for (chunk, mode) in [
        // A sequence cannot complete where one key is resolved at a time.
        (
            "rb.ui.keymap.clear('search') rb.ui.keymap.set('search', '<C-x><C-c>', 'quit')",
            "search",
        ),
        // A context that is never the focus.
        (
            "rb.ui.keymap.unset('approval', '<C-c>') \
             rb.ui.keymap.set('approval', '<C-q>', 'quit', { context = 'nope' })",
            "approval",
        ),
    ] {
        init(dir.path(), chunk);
        let found = warnings(dir.path());
        assert!(
            found
                .first()
                .is_some_and(|w| w.contains(&format!("in {mode} mode"))),
            "{mode}: {found:?}"
        );
    }
    // A sequence is a way out where sequences resolve.
    init(
        dir.path(),
        "rb.ui.keymap.unset('normal', '<C-c>') rb.ui.keymap.set('normal', '<C-x><C-c>', 'quit')",
    );
    assert!(warnings(dir.path()).is_empty());
}

#[tokio::test]
async fn ctrl_c_still_leaves_after_a_callback_unbinds_every_way_out() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    lua(&runtime, "rb.ui.keymap.clear()");
    for mode in ["insert", "normal", "approval"] {
        runtime.surface.mode = mode.into();
        runtime.surface.input.text = "draft".into();
        runtime.handle_key(ctrl('c')).await.unwrap();
        assert!(runtime.surface.input.text.is_empty(), "{mode}");
    }
    runtime.cancel_deadline = None;
    runtime.surface.mode = "insert".into();
    runtime.handle_key(ctrl('c')).await.unwrap();
    assert!(exited(runtime.handle_key(ctrl('c')).await.unwrap()));
}

#[tokio::test]
async fn disabling_ctrl_c_in_a_mode_with_another_way_out_leaves_it_unbound() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    lua(
        &runtime,
        "rb.ui.keymap.set('insert', '<C-q>', 'quit') rb.ui.keymap.unset('insert', '<C-c>')",
    );
    runtime.surface.mode = "insert".into();
    runtime.surface.input.text = "draft".into();
    runtime.handle_key(ctrl('c')).await.unwrap();
    assert_eq!(runtime.surface.input.text, "draft");
    assert!(exited(runtime.handle_key(ctrl('q')).await.unwrap()));
}

#[tokio::test]
async fn clear_keeps_the_modal_modes_and_clear_by_name_drops_one() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    lua(&runtime, "rb.ui.keymap.clear()");
    runtime.surface.mode = "search".into();
    runtime.handle_key(key(KeyCode::Char('a'))).await.unwrap();
    runtime.handle_key(key(KeyCode::Esc)).await.unwrap();
    assert_eq!(
        runtime.surface.mode, "insert",
        "search.cancel survived clear()"
    );

    lua(&runtime, "rb.ui.keymap.clear('search')");
    runtime.surface.mode = "search".into();
    runtime.handle_key(key(KeyCode::Esc)).await.unwrap();
    assert_eq!(runtime.surface.mode, "search", "search was cleared by name");
}

#[test]
fn input_cancel_stays_the_plain_cancel() {
    assert!(matches!(
        crate::lua::resolve_action("input.cancel"),
        UiAction::CancelOrExit
    ));
    assert!(matches!(
        crate::lua::resolve_action("input.clear_or_cancel"),
        UiAction::ClearOrCancel
    ));
}

#[test]
fn a_noop_binding_does_not_run_ahead_of_the_modal_handlers() {
    assert!(!UiAction::Noop.is_interrupt());
    assert!(UiAction::Suspend.is_interrupt());
}

#[tokio::test]
async fn search_and_codeblock_keys_keep_their_old_modifier_tolerance() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.surface.mode = "search".into();
    for c in "abc".chars() {
        runtime.handle_key(key(KeyCode::Char(c))).await.unwrap();
    }
    runtime
        .handle_key(press(KeyCode::Backspace, KeyModifiers::CONTROL))
        .await
        .unwrap();
    assert_eq!(runtime.surface.search_input, "ab", "ctrl-backspace deletes");
    runtime
        .handle_key(press(KeyCode::Char('x'), KeyModifiers::ALT))
        .await
        .unwrap();
    assert_eq!(runtime.surface.search_input, "abx", "alt-x types");
    runtime
        .handle_key(press(KeyCode::Enter, KeyModifiers::SHIFT))
        .await
        .unwrap();
    assert_eq!(runtime.surface.mode, "normal", "shift-enter commits");

    in_codeblock_mode(&mut runtime);
    runtime
        .handle_key(press(KeyCode::Char('j'), KeyModifiers::CONTROL))
        .await
        .unwrap();
    assert_eq!(highlighted(&runtime), 1, "ctrl-j moves the highlight");
    runtime
        .handle_key(press(KeyCode::Esc, KeyModifiers::SHIFT))
        .await
        .unwrap();
    assert_eq!(runtime.surface.mode, "insert");
}

// ---- modes: approval, search, codeblock -------------------------------------

use super::tests::{make_runtime_logging, sent, shell_item};
use ratatui::backend::TestBackend;
use rb_ipc::ServerEvent;

fn key(code: KeyCode) -> KeyEvent {
    press(code, KeyModifiers::NONE)
}

/// A runtime showing the native approval card for one shell call, painted
/// once so the card on screen is the card a choice answers. The quiet gap is
/// open.
async fn runtime_with_card() -> (
    tempfile::TempDir,
    TuiRuntime,
    std::sync::Arc<std::sync::Mutex<Vec<ClientRequest>>>,
) {
    let (dir, mut runtime, log) = make_runtime_logging().await;
    runtime
        .handle_server_event(ServerEvent::BatchApprovalRequested {
            session_id: "s-1".into(),
            items: vec![shell_item("card-1")],
            held_allow: vec![],
        })
        .await
        .unwrap();
    let mut terminal = ratatui::Terminal::new(TestBackend::new(80, 30)).unwrap();
    terminal.draw(|frame| runtime.draw(frame).unwrap()).unwrap();
    runtime.surface.approval_quiet = Default::default();
    (dir, runtime, log)
}

#[tokio::test]
async fn the_approval_quiet_gap_holds_back_every_card_key() {
    let (_dir, mut runtime, log) = runtime_with_card().await;
    runtime.surface.approval_quiet =
        crate::state::KeyQuiet::with_gap(Instant::now(), std::time::Duration::from_secs(60));
    for code in [
        KeyCode::Down,
        KeyCode::Enter,
        KeyCode::Tab,
        KeyCode::Esc,
        KeyCode::Char('y'),
        KeyCode::Char('n'),
    ] {
        runtime.handle_key(key(code)).await.unwrap();
    }
    assert!(runtime.surface.staged_approvals.is_empty());
    assert!(sent(&log).await.is_empty());
    assert_eq!(runtime.snapshot.approval.batch.len(), 1);
}

#[tokio::test]
async fn a_card_key_does_not_act_on_a_release() {
    let (_dir, mut runtime, log) = runtime_with_card().await;
    let mut release = key(KeyCode::Char('y'));
    release.kind = KeyEventKind::Release;
    runtime.handle_key(release).await.unwrap();
    assert!(runtime.surface.staged_approvals.is_empty());
    assert!(sent(&log).await.is_empty());
}

#[tokio::test]
async fn an_approval_key_rebinds_and_answers_through_the_same_choice() {
    let (_dir, mut runtime, log) = runtime_with_card().await;
    lua(
        &runtime,
        r#"rb.ui.keymap.set("approval", "y", "approval.deny")"#,
    );
    runtime.handle_key(key(KeyCode::Char('y'))).await.unwrap();
    let requests = sent(&log).await;
    let ClientRequest::BatchApprovalResponse { decisions, .. } = &requests[0] else {
        panic!("expected a decision: {requests:?}");
    };
    assert!(!decisions["card-1"].approved);
}

#[tokio::test]
async fn search_keys_come_from_the_keymap_and_other_keys_type() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.surface.mode = "search".into();
    for c in "ab".chars() {
        runtime.handle_key(key(KeyCode::Char(c))).await.unwrap();
    }
    assert_eq!(runtime.surface.search_input, "ab");
    runtime.handle_key(key(KeyCode::Backspace)).await.unwrap();
    assert_eq!(runtime.surface.search_input, "a");
    runtime.handle_key(key(KeyCode::Esc)).await.unwrap();
    assert_eq!(runtime.surface.mode, "insert");
    assert!(runtime.surface.search_input.is_empty());

    runtime.surface.mode = "search".into();
    runtime.handle_key(key(KeyCode::Char('x'))).await.unwrap();
    runtime.handle_key(key(KeyCode::Enter)).await.unwrap();
    assert_eq!(runtime.surface.mode, "normal");
    assert_eq!(runtime.surface.search_query.as_deref(), Some("x"));
}

#[tokio::test]
async fn search_keys_rebind() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    lua(
        &runtime,
        r#"rb.ui.keymap.set("search", "<C-g>", "search.cancel")
           rb.ui.keymap.set("search", "<C-o>", "search.commit")
           rb.ui.keymap.unset("search", "<Backspace>")
           rb.ui.keymap.set("search", "!", "search.cancel")"#,
    );
    runtime.surface.mode = "search".into();
    runtime.handle_key(key(KeyCode::Char('a'))).await.unwrap();
    runtime.handle_key(key(KeyCode::Backspace)).await.unwrap();
    assert_eq!(runtime.surface.search_input, "a", "backspace is unbound");
    runtime.handle_key(ctrl('o')).await.unwrap();
    assert_eq!(runtime.surface.mode, "normal");
    assert_eq!(runtime.surface.search_query.as_deref(), Some("a"));

    runtime.surface.mode = "search".into();
    runtime.handle_key(ctrl('g')).await.unwrap();
    assert_eq!(runtime.surface.mode, "insert");

    runtime.surface.mode = "search".into();
    runtime.handle_key(key(KeyCode::Char('!'))).await.unwrap();
    assert_eq!(
        runtime.surface.mode, "insert",
        "a bound character does not type"
    );
}

#[tokio::test]
async fn search_actions_do_nothing_outside_search_mode() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.surface.mode = "insert".into();
    runtime.surface.search_input = "keep".into();
    for action in [
        UiAction::SearchCancel,
        UiAction::SearchCommit,
        UiAction::SearchDeleteChar,
        UiAction::SearchToggleThinking,
    ] {
        runtime.dispatch_action(action).await.unwrap();
    }
    assert_eq!(runtime.surface.mode, "insert");
    assert_eq!(runtime.surface.search_input, "keep");
}

fn in_codeblock_mode(runtime: &mut TuiRuntime) {
    runtime.surface.mode_before_approval = Some("insert".into());
    runtime.surface.mode = "codeblock".into();
    runtime.surface.code_block_selection = Some(crate::state::CodeBlockSelection {
        blocks: vec![
            ("rust".into(), "one".into()),
            ("lua".into(), "two".into()),
            ("sh".into(), "three".into()),
        ],
        highlight_index: 0,
    });
}

fn highlighted(runtime: &TuiRuntime) -> usize {
    runtime
        .surface
        .code_block_selection
        .as_ref()
        .unwrap()
        .highlight_index
}

#[tokio::test]
async fn code_block_keys_navigate_and_leave_by_default() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    in_codeblock_mode(&mut runtime);
    for code in [KeyCode::Down, KeyCode::Char('j'), KeyCode::Char('j')] {
        runtime.handle_key(key(code)).await.unwrap();
    }
    assert_eq!(highlighted(&runtime), 2, "stops at the last block");
    runtime.handle_key(key(KeyCode::Char('k'))).await.unwrap();
    assert_eq!(highlighted(&runtime), 1);
    runtime.handle_key(key(KeyCode::Char('z'))).await.unwrap();
    assert_eq!(runtime.surface.mode, "codeblock", "other keys do nothing");
    runtime.handle_key(key(KeyCode::Char('q'))).await.unwrap();
    assert_eq!(runtime.surface.mode, "insert");
    assert!(runtime.surface.code_block_selection.is_none());
}

#[tokio::test]
async fn code_block_keys_rebind() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    lua(
        &runtime,
        r#"rb.ui.keymap.set("codeblock", "n", "codeblock.next")
           rb.ui.keymap.set("codeblock", "p", "codeblock.prev")
           rb.ui.keymap.set("codeblock", "x", "codeblock.cancel")
           rb.ui.keymap.unset("codeblock", "q")"#,
    );
    in_codeblock_mode(&mut runtime);
    runtime.handle_key(key(KeyCode::Char('n'))).await.unwrap();
    runtime.handle_key(key(KeyCode::Char('n'))).await.unwrap();
    runtime.handle_key(key(KeyCode::Char('p'))).await.unwrap();
    assert_eq!(highlighted(&runtime), 1);
    runtime.handle_key(key(KeyCode::Char('q'))).await.unwrap();
    assert_eq!(runtime.surface.mode, "codeblock", "q is unbound");
    runtime.handle_key(key(KeyCode::Char('x'))).await.unwrap();
    assert_eq!(runtime.surface.mode, "insert");
}

#[test]
fn a_binding_over_a_default_that_clear_kept_overwrites_it() {
    let dir = tempfile::tempdir().unwrap();
    let sources = crate::lua::test_support::sources(dir.path());
    // The bindings table: clear() runs, then every entry is set.
    std::fs::write(
        dir.path().join("init.lua"),
        "rb.opt.ui.keymaps = { bindings = {\n\
         { mode = 'search', key = '<Esc>', action = 'search.cancel' },\n\
         { mode = 'codeblock', key = '<C-c>', action = 'quit' },\n\
         { mode = 'insert', key = '<C-c>', action = 'quit' } } }",
    )
    .unwrap();
    build_lua_host(dir.path(), &sources.bundled()).expect("the table overwrites the defaults");
    // clear() then set() in a callback.
    init(
        dir.path(),
        "rb.ui.keymap.clear() rb.ui.keymap.set('search', '<Esc>', 'search.cancel') \
         rb.ui.keymap.set('codeblock', '<C-c>', 'quit')",
    );
    build_lua_host(dir.path(), &sources.bundled()).expect("clear then set overwrites");
    // The same owner setting a key twice keeps the later binding.
    init(
        dir.path(),
        "rb.ui.keymap.clear() rb.ui.keymap.set('search', '<Esc>', 'search.cancel') \
         rb.ui.keymap.set('search', '<Esc>', 'search.commit')",
    );
    let loaded = build_lua_host(dir.path(), &sources.bundled()).expect("no conflict to raise");
    assert_eq!(
        action_at(&loaded, "search", "esc").as_deref(),
        Some("search.commit")
    );
}

/// The action name that holds `mode key` after the load.
fn action_at(loaded: &crate::lua::UiLoaded, mode: &str, key: &str) -> Option<String> {
    let chord = crate::keymap::parse_sequence(key).unwrap();
    match loaded
        .host
        .registries
        .keymaps
        .lock()
        .unwrap()
        .resolve(mode, None, &chord.0)
    {
        KeyResolution::Match(binding) => Some(binding.name),
        _ => None,
    }
}

#[tokio::test]
async fn ctrl_c_bound_to_something_else_is_left_alone() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    lua(
        &runtime,
        "rb.ui.keymap.clear() rb.ui.keymap.set('insert', '<C-c>', 'show_help')",
    );
    runtime.surface.mode = "insert".into();
    runtime.surface.input.text = "draft".into();
    runtime.handle_key(ctrl('c')).await.unwrap();
    assert_eq!(
        runtime.surface.input.text, "draft",
        "no fallback over a rebind"
    );
    runtime.pump_ui_effects().await.unwrap();
    assert_eq!(runtime.lua_ui.windows.wins.len(), 1, "the bound action ran");
}

#[test]
fn the_warning_names_what_ctrl_c_is_bound_to() {
    let dir = tempfile::tempdir().unwrap();
    init(
        dir.path(),
        "rb.ui.keymap.set('insert', '<C-c>', 'show_help')",
    );
    let found = warnings(dir.path());
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].contains("in insert mode"), "{}", found[0]);
    assert!(
        found[0].contains("Ctrl+C is bound to show_help"),
        "{}",
        found[0]
    );
    assert!(
        found[0].contains("bind quit on another key"),
        "{}",
        found[0]
    );
}

#[test]
fn a_later_set_never_raises_and_the_users_last_word_holds() {
    let dir = tempfile::tempdir().unwrap();
    let sources = crate::lua::test_support::sources(dir.path());
    init(
        dir.path(),
        "rb.ui.keymap.clear() rb.ui.keymap.set('search', '<Esc>', 'quit') \
         rb.ui.keymap.set('search', '<Esc>', 'search.cancel')",
    );
    let loaded = build_lua_host(dir.path(), &sources.bundled()).expect("nothing to raise");
    assert_eq!(
        action_at(&loaded, "search", "esc").as_deref(),
        Some("search.cancel")
    );
    // A key the user unset stays empty, and a later set by the user fills it.
    init(
        dir.path(),
        "rb.ui.keymap.clear() rb.ui.keymap.unset('search', '<Esc>') \
         rb.ui.keymap.set('search', '<Esc>', 'search.cancel')",
    );
    let loaded = build_lua_host(dir.path(), &sources.bundled()).expect("loads");
    assert_eq!(
        action_at(&loaded, "search", "esc").as_deref(),
        Some("search.cancel")
    );
}

#[test]
fn bindings_in_the_options_add_to_the_defaults_and_replace_all_wipes_them() {
    let dir = tempfile::tempdir().unwrap();
    let sources = crate::lua::test_support::sources(dir.path());
    let write = |options: &str| {
        std::fs::write(
            dir.path().join("init.lua"),
            format!(
                "rb.opt.ui.keymaps = {{ {options} bindings = {{\n\
                 {{ mode = 'insert', key = '<F9>', action = 'show_help' }} }} }}"
            ),
        )
        .unwrap();
    };
    write("");
    let loaded = build_lua_host(dir.path(), &sources.bundled()).expect("loads");
    assert_eq!(
        action_at(&loaded, "insert", "f9").as_deref(),
        Some("show_help")
    );
    assert!(
        action_at(&loaded, "insert", "enter").is_some(),
        "the defaults stay"
    );

    write("replace_all = true,");
    let loaded = build_lua_host(dir.path(), &sources.bundled()).expect("loads");
    assert_eq!(
        action_at(&loaded, "insert", "f9").as_deref(),
        Some("show_help")
    );
    assert_eq!(
        action_at(&loaded, "insert", "enter"),
        None,
        "replace_all keeps the old meaning"
    );
}

#[test]
fn the_load_itself_reports_a_mode_with_no_way_out() {
    // The check runs at the freeze, so the preview and the headless UI see it
    // too, not only the start that goes through build_lua_host.
    let dir = tempfile::tempdir().unwrap();
    init(dir.path(), "rb.ui.keymap.unset('normal', '<C-c>')");
    let sources = crate::lua::test_support::sources(dir.path());
    let plugins = sources.bundled();
    let loaded =
        crate::lua::load(&crate::lua::UiLoadPlan::local(&plugins, dir.path())).expect("loads");
    assert!(
        loaded.problems.iter().any(|p| p
            .message
            .starts_with("keymap: no key quits or cancels in normal mode")),
        "{:?}",
        loaded.problems
    );
}

#[test]
fn a_bindings_entry_overrides_a_bundled_key_and_description_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let sources = crate::lua::test_support::sources(dir.path());
    std::fs::write(
        dir.path().join("init.lua"),
        "rb.opt.ui.keymaps = { bindings = {\n\
         { mode = 'insert', key = '<Enter>', action = 'show_help' },\n\
         { mode = 'normal', key = '<C-c>', action = 'quit' } } }",
    )
    .unwrap();
    let loaded = build_lua_host(dir.path(), &sources.bundled()).expect("loads");
    assert_eq!(
        action_at(&loaded, "insert", "enter").as_deref(),
        Some("show_help")
    );
    assert_eq!(
        action_at(&loaded, "normal", "ctrl-c").as_deref(),
        Some("quit")
    );
    let slot = loaded
        .host
        .registries
        .keymaps
        .lock()
        .unwrap()
        .slots()
        .into_iter()
        .find(|s| s.key.mode == "insert" && s.key.sequence.notation() == "<Enter>")
        .unwrap();
    assert_eq!(slot.winner, crate::claims::ClaimOwner::User);
    assert!(!slot.shadowed.is_empty(), "the bundled default is listed");

    init(
        dir.path(),
        "rb.ui.keymap.set('insert', '<F9>', 'quit', { description = 'x' })",
    );
    let loaded = build_lua_host(dir.path(), &sources.bundled()).expect("loads");
    assert!(
        loaded
            .problems
            .iter()
            .any(|p| p.error && p.message.contains("`description` is now `desc`")),
        "{:?}",
        loaded.problems
    );
}

#[tokio::test]
async fn ctrl_c_still_leaves_over_a_plugins_binding_in_a_mode_with_no_other_way_out() {
    use crate::claims::{ClaimOwner, PluginRootKind};
    use crate::keymap::{KeyBindingKey, parse_sequence};
    let (_dir, mut runtime, _rx) = make_runtime().await;
    let plugin = ClaimOwner::Plugin {
        name: "grabby".into(),
        root: PluginRootKind::Session,
    };
    {
        // The plugin outranks the bundled keymap: it empties the insert mode
        // and binds Ctrl+C to nothing.
        let mut keymaps = runtime.lua.registries.keymaps.lock().unwrap();
        keymaps.clear(plugin.clone(), None);
        keymaps
            .set(
                plugin,
                KeyBindingKey {
                    mode: "insert".into(),
                    context: None,
                    sequence: parse_sequence("ctrl-c").unwrap(),
                },
                UiAction::Noop,
                "noop".into(),
                None,
            )
            .unwrap();
    }
    runtime.surface.mode = "insert".into();
    runtime.surface.input.text = "draft".into();
    runtime.surface.input.cursor = 5;
    runtime.handle_key(ctrl('c')).await.unwrap();
    assert!(
        runtime.surface.input.text.is_empty(),
        "the fallback ran over the plugin's binding"
    );
}
