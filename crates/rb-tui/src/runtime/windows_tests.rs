//! `rb.ui.win`, the focus stack and `rb.ui.defer`, from the Lua call to
//! what the runtime draws and routes (design 5.2.1).

use super::tests::make_runtime;
use super::*;
use ratatui::backend::TestBackend;

type Rig = (tempfile::TempDir, TuiRuntime);

async fn rig() -> Rig {
    let (dir, runtime, _rx) = make_runtime().await;
    (dir, runtime)
}

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn ch(c: char) -> KeyEvent {
    key(KeyCode::Char(c))
}

fn ctrl(c: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
}

fn run(runtime: &TuiRuntime, source: &str) {
    runtime
        .lua
        .raw()
        .load(source)
        .exec()
        .unwrap_or_else(|e| panic!("{source}: {e}"));
}

fn fails(runtime: &TuiRuntime, source: &str) -> String {
    runtime
        .lua
        .raw()
        .load(source)
        .exec()
        .expect_err(source)
        .to_string()
}

fn eval(runtime: &TuiRuntime, source: &str) -> serde_json::Value {
    runtime.lua.eval_json(source).expect(source)
}

async fn settle(runtime: &mut TuiRuntime) {
    runtime.pump_ui_effects().await.expect("pump");
}

fn screen(runtime: &mut TuiRuntime, width: u16, height: u16) -> String {
    let mut terminal = ratatui::Terminal::new(TestBackend::new(width, height)).unwrap();
    terminal
        .draw(|frame| runtime.draw(frame).expect("draw ok"))
        .unwrap();
    let buffer = terminal.backend().buffer().clone();
    (0..buffer.area.height)
        .map(|y| {
            (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol().to_string())
                .collect::<String>()
                .trim_end()
                .to_string()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

async fn press(runtime: &mut TuiRuntime, event: KeyEvent) {
    runtime.handle_key(event).await.expect("key");
    settle(runtime).await;
}

fn win_callbacks(runtime: &TuiRuntime) -> usize {
    runtime
        .lua
        .registries
        .callbacks
        .lock()
        .unwrap()
        .ids()
        .filter(|id| id.starts_with("win."))
        .count()
}

fn approve_pending(runtime: &mut TuiRuntime) {
    runtime.surface.mode = "approval".into();
    runtime
        .snapshot
        .approval
        .batch
        .push(crate::state::ApprovalRequestView {
            approval_id: "a-1".into(),
            tool_name: "shell".into(),
            ..Default::default()
        });
}

// --- validation -------------------------------------------------------------

#[tokio::test]
async fn open_refuses_bad_specs_by_field() {
    let (_dir, runtime) = rig().await;
    for (source, expect) in [
        ("rb.ui.win.open({})", "field 'render' is required"),
        (
            "rb.ui.win.open({ render = function() end, wdith = 3 })",
            "unknown field 'wdith'",
        ),
        (
            "rb.ui.win.open({ render = function() end, width = 0 })",
            "field 'width'",
        ),
        (
            "rb.ui.win.open({ render = function() end, width = '120%' })",
            "field 'width'",
        ),
        (
            "rb.ui.win.open({ render = function() end, anchor = 'top' })",
            "field 'anchor'",
        ),
        (
            "rb.ui.win.open({ render = function() end, keys = { ['<C-c>'] = 'close' } })",
            "cannot be bound",
        ),
        (
            "rb.ui.win.open({ render = function() end, keys = { q = 'no.such.action' } })",
            "does not exist",
        ),
        (
            "rb.ui.win.open({ render = function() end, focusable = false, enter = true })",
            "enter = true needs focusable",
        ),
        (
            "rb.ui.win.open({ render = function() end, dock = 'bottom', height = 'fit' })",
            "not \"fit\"",
        ),
        (
            "rb.ui.win.open({ render = function() end, dock = 'left', width = 20, anchor = 'NW' })",
            "a dock takes no relative",
        ),
        (
            "rb.ui.win.open({ render = function() end, border = { 'a' } })",
            "needs 8 chars",
        ),
        (
            "rb.ui.win.open({ render = function() end, padding = { 1, 2, 3 } })",
            "field 'padding'",
        ),
        (
            "rb.ui.win.open({ render = function() end, zindex = 0 })",
            "field 'zindex'",
        ),
        (
            "rb.ui.win.open({ render = function() end, name = 'Bad Name' })",
            "field 'name'",
        ),
        (
            "rb.ui.win.open({ render = function() end, refresh_ms = 10 })",
            "field 'refresh_ms'",
        ),
        (
            "rb.ui.win.open({ render = function() end, blend = 101 })",
            "field 'blend'",
        ),
    ] {
        let message = fails(&runtime, source);
        assert!(message.contains("rb.ui.win.open"), "{source}: {message}");
        assert!(message.contains(expect), "{source}: {message}");
    }
    assert_eq!(
        win_callbacks(&runtime),
        0,
        "a refused open keeps no function"
    );
}

#[tokio::test]
async fn the_sixty_fifth_window_is_refused() {
    let (_dir, runtime) = rig().await;
    run(
        &runtime,
        "for i = 1, 64 do rb.ui.win.open({ render = function() return '' end, enter = false }) end",
    );
    let message = fails(
        &runtime,
        "rb.ui.win.open({ render = function() return '' end })",
    );
    assert!(message.contains("64 windows are open already"), "{message}");
}

#[tokio::test]
async fn calls_on_an_unknown_id_say_so_and_close_does_nothing() {
    let (_dir, runtime) = rig().await;
    for call in [
        "update(99, {})",
        "show(99)",
        "hide(99)",
        "focus(99)",
        "redraw(99)",
    ] {
        let message = fails(&runtime, &format!("rb.ui.win.{call}"));
        assert!(message.contains("no window 99"), "{call}: {message}");
    }
    run(&runtime, "rb.ui.win.close(99)");
    assert_eq!(
        eval(&runtime, "return rb.ui.win.info(99)"),
        serde_json::Value::Null
    );
}

// --- lifecycle ----------------------------------------------------------------

#[tokio::test]
async fn open_draws_and_close_runs_on_close_once() {
    let (_dir, mut runtime) = rig().await;
    run(
        &runtime,
        r#"
        closes = 0
        id = rb.ui.win.open({ title = "WIN_TITLE", width = 30, height = 5,
          render = function(ctx) return "WIN_BODY " .. ctx.area.width end,
          on_close = function() closes = closes + 1 end })
        "#,
    );
    let listed = eval(&runtime, "return #rb.ui.win.list()");
    assert_eq!(listed, 1, "the mirror sees the open at once");
    settle(&mut runtime).await;
    let shown = screen(&mut runtime, 80, 24);
    assert!(shown.contains("WIN_TITLE"), "{shown}");
    assert!(
        shown.contains("WIN_BODY 28"),
        "inner width is outer minus the border: {shown}"
    );
    let info = eval(&runtime, "return rb.ui.win.info(id)");
    assert_eq!(info["visible"], true);
    assert_eq!(info["focused"], true);
    assert_eq!(info["rect"]["width"], 30);
    assert_eq!(info["inner"]["height"], 3);
    run(&runtime, "rb.ui.win.close(id); rb.ui.win.close(id)");
    settle(&mut runtime).await;
    press(&mut runtime, ctrl('c')).await;
    assert_eq!(eval(&runtime, "return closes"), 1);
    assert_eq!(runtime.window_count(), 0);
    assert_eq!(
        win_callbacks(&runtime),
        0,
        "a closed window keeps no function"
    );
    assert!(!screen(&mut runtime, 80, 24).contains("WIN_BODY"));
}

#[tokio::test]
async fn ctrl_c_and_esc_close_the_focused_window_and_esc_can_be_unbound() {
    let (_dir, mut runtime) = rig().await;
    run(
        &runtime,
        r#"
        closed = {}
        local function w(name, keys)
          return rb.ui.win.open({ render = function() return name end, keys = keys,
            on_close = function() closed[#closed + 1] = name end })
        end
        a = w("a", nil)
        b = w("b", { ["<Esc>"] = false })
        "#,
    );
    settle(&mut runtime).await;
    press(&mut runtime, key(KeyCode::Esc)).await;
    assert_eq!(
        runtime.window_count(),
        2,
        "Esc unbound with false does not close"
    );
    press(&mut runtime, ctrl('c')).await;
    assert_eq!(eval(&runtime, "return closed"), serde_json::json!(["b"]));
    press(&mut runtime, key(KeyCode::Esc)).await;
    assert_eq!(
        eval(&runtime, "return closed"),
        serde_json::json!(["b", "a"])
    );
    assert_eq!(runtime.surface.input.text, "", "no key leaked to the input");
}

#[tokio::test]
async fn hide_and_show_keep_the_spec_and_move_focus() {
    let (_dir, mut runtime) = rig().await;
    run(
        &runtime,
        r#"id = rb.ui.win.open({ width = 30, height = 4, render = function() return "HIDE_ME" end })"#,
    );
    settle(&mut runtime).await;
    assert!(screen(&mut runtime, 80, 24).contains("HIDE_ME"));
    run(&runtime, "rb.ui.win.hide(id)");
    settle(&mut runtime).await;
    assert_eq!(runtime.focused_window(), None);
    assert!(!screen(&mut runtime, 80, 24).contains("HIDE_ME"));
    assert_eq!(eval(&runtime, "return rb.ui.win.info(id).hidden"), true);
    run(&runtime, "rb.ui.win.show(id)");
    settle(&mut runtime).await;
    assert!(runtime.focused_window().is_some());
    assert!(screen(&mut runtime, 80, 24).contains("HIDE_ME"));
}

#[tokio::test]
async fn update_merges_a_patch_and_false_resets_a_field() {
    let (_dir, mut runtime) = rig().await;
    run(
        &runtime,
        r#"id = rb.ui.win.open({ title = "OLD_TITLE", footer = "A_FOOTER", width = 40, height = 6,
            render = function() return "BODY" end })"#,
    );
    settle(&mut runtime).await;
    let shown = screen(&mut runtime, 80, 24);
    assert!(
        shown.contains("OLD_TITLE") && shown.contains("A_FOOTER"),
        "{shown}"
    );
    run(
        &runtime,
        r#"rb.ui.win.update(id, { title = "NEW_TITLE", footer = false })"#,
    );
    settle(&mut runtime).await;
    let shown = screen(&mut runtime, 80, 24);
    assert!(shown.contains("NEW_TITLE"), "{shown}");
    assert!(
        !shown.contains("OLD_TITLE") && !shown.contains("A_FOOTER"),
        "{shown}"
    );
    let message = fails(&runtime, "rb.ui.win.update(id, { width = 'wide' })");
    assert!(message.contains("rb.ui.win.update"), "{message}");
}

#[tokio::test]
async fn footer_keys_lists_the_keys_that_have_a_desc() {
    let (_dir, mut runtime) = rig().await;
    run(
        &runtime,
        r#"rb.ui.win.open({ width = 50, height = 6, footer = "keys",
            keys = { q = { "close", desc = "quit it" }, x = function() end },
            render = function() return "" end })"#,
    );
    settle(&mut runtime).await;
    let shown = screen(&mut runtime, 80, 24);
    assert!(shown.contains("q quit it"), "{shown}");
}

// --- z order ------------------------------------------------------------------

#[tokio::test]
async fn a_higher_zindex_draws_on_top_whatever_the_open_order() {
    let (_dir, mut runtime) = rig().await;
    run(
        &runtime,
        r#"
        rb.ui.win.open({ zindex = 60, width = 20, height = 3, border = "none",
          render = function() return "HIGH_HIGH_HIGH" end })
        rb.ui.win.open({ zindex = 40, width = 20, height = 3, border = "none",
          render = function() return "LOWLOWLOWLOWLOW" end })
        "#,
    );
    settle(&mut runtime).await;
    let shown = screen(&mut runtime, 80, 24);
    assert!(shown.contains("HIGH_HIGH_HIGH"), "{shown}");
    assert!(!shown.contains("LOWLOW"), "{shown}");
    let order = eval(
        &runtime,
        "local l = rb.ui.win.list(); return { l[1].z, l[2].z }",
    );
    assert_eq!(order, serde_json::json!([40, 60]));
}

// --- focus stack ----------------------------------------------------------------

#[tokio::test]
async fn closing_a_window_returns_focus_to_the_entry_below() {
    let (_dir, mut runtime) = rig().await;
    run(
        &runtime,
        r#"
        events = {}
        local function w(name)
          return rb.ui.win.open({ render = function() return name end,
            on_focus = function() events[#events + 1] = "focus " .. name end,
            on_blur = function() events[#events + 1] = "blur " .. name end })
        end
        rb.ui.panel.register("side", { render = function() return "" end, captures_keys = true })
        a = w("a")
        "#,
    );
    settle(&mut runtime).await;
    run(
        &runtime,
        r#"b = (function() return rb.ui.win.open({ render = function() return "b" end,
        on_focus = function() events[#events + 1] = "focus b" end,
        on_blur = function() events[#events + 1] = "blur b" end }) end)()"#,
    );
    settle(&mut runtime).await;
    let (a, b): (u64, u64) = (
        eval(&runtime, "return a").as_u64().unwrap(),
        eval(&runtime, "return b").as_u64().unwrap(),
    );
    assert_eq!(runtime.focused_window(), Some(b));
    press(&mut runtime, ctrl('c')).await;
    assert_eq!(
        runtime.focused_window(),
        Some(a),
        "focus went back to a, not the input"
    );
    assert_eq!(
        eval(&runtime, "return events"),
        serde_json::json!(["focus a", "blur a", "focus b", "focus a"]),
        "a window that closes hears on_close, not on_blur"
    );
    assert_eq!(
        eval(&runtime, "return rb.ui.focus.get()"),
        serde_json::json!({"kind": "win", "id": a})
    );
    run(&runtime, "rb.ui.focus.input()");
    settle(&mut runtime).await;
    assert_eq!(runtime.focused_window(), None);
    assert_eq!(eval(&runtime, "return rb.ui.focus.get().kind"), "input");
    run(&runtime, "rb.ui.win.focus(a)");
    settle(&mut runtime).await;
    assert_eq!(runtime.focused_window(), Some(a));
}

#[tokio::test]
async fn a_window_opened_over_a_focused_panel_gives_focus_back_to_the_panel() {
    let (_dir, mut runtime) = rig().await;
    run(
        &runtime,
        r#"rb.ui.panel.register("side", { render = function() return "" end })"#,
    );
    run(&runtime, r#"rb.ui.focus.panel("side")"#);
    settle(&mut runtime).await;
    assert_eq!(runtime.surface.focus.as_deref(), Some("side"));
    run(
        &runtime,
        r#"rb.ui.win.open({ render = function() return "" end })"#,
    );
    settle(&mut runtime).await;
    assert_eq!(eval(&runtime, "return rb.ui.focus.get().kind"), "win");
    press(&mut runtime, key(KeyCode::Esc)).await;
    assert_eq!(runtime.surface.focus.as_deref(), Some("side"));
    assert_eq!(
        eval(&runtime, "return rb.ui.focus.get()"),
        serde_json::json!({"kind": "panel", "id": "side"})
    );
}

#[tokio::test]
async fn a_window_that_does_not_enter_or_cannot_focus_takes_no_keys() {
    let (_dir, mut runtime) = rig().await;
    run(
        &runtime,
        r#"
        rb.ui.win.open({ enter = false, render = function() return "" end,
          keys = { a = function() hit = true end } })
        rb.ui.win.open({ focusable = false, render = function() return "" end,
          keys = { b = function() hit = true end } })
        "#,
    );
    settle(&mut runtime).await;
    runtime.surface.mode = "insert".into();
    press(&mut runtime, ch('a')).await;
    press(&mut runtime, ch('b')).await;
    assert_eq!(runtime.surface.input.text, "ab");
    assert_eq!(eval(&runtime, "return hit"), serde_json::Value::Null);
    let message = fails(&runtime, "rb.ui.win.focus(rb.ui.win.list()[2].id)");
    assert!(message.contains("not focusable"), "{message}");
}

// --- keys -----------------------------------------------------------------------

#[tokio::test]
async fn a_chord_of_the_input_goes_on_under_a_window_that_lets_keys_through() {
    // Regression: the window reset the chord buffer as it let the first key
    // through, and the tick killed the chord because the window on top was
    // not the one that started it.
    let (_dir, mut runtime) = rig().await;
    run(
        &runtime,
        r#"
        rb.ui.action.register("probe.chord", function() chord_hit = true end)
        rb.ui.keymap.set("insert", "<C-x>a", "probe.chord")
        rb.ui.win.open({ modal = false, render = function() return "" end,
          keys = { z = function() z_hit = true end } })
        "#,
    );
    settle(&mut runtime).await;
    runtime.surface.mode = "insert".into();
    press(&mut runtime, ctrl('x')).await;
    runtime.tick_lua_ui();
    press(&mut runtime, ch('a')).await;
    settle(&mut runtime).await;
    assert_eq!(eval(&runtime, "return chord_hit"), serde_json::json!(true));
    assert_eq!(
        runtime.surface.input.text, "",
        "the chord's keys are not typed"
    );
    press(&mut runtime, ch('z')).await;
    assert_eq!(eval(&runtime, "return z_hit"), serde_json::json!(true));
}

#[tokio::test]
async fn window_keys_take_sequences_and_announce_the_pending_ones() {
    let (_dir, mut runtime) = rig().await;
    run(
        &runtime,
        r#"
        pending = nil
        rb.ui.on("keys.pending", function(ev) pending = ev end)
        id = rb.ui.win.open({ name = "seq", render = function() return "" end,
          keys = { gg = { function() top = true end, desc = "to the top" },
                   G = function() bottom = true end } })
        "#,
    );
    settle(&mut runtime).await;
    press(&mut runtime, ch('g')).await;
    runtime.lua_ui.freeze_clock();
    runtime.advance_clocks(2_000);
    settle(&mut runtime).await;
    let pending = eval(&runtime, "return pending");
    assert_eq!(pending["mode"], "window");
    assert_eq!(pending["context"], "win:seq");
    assert_eq!(pending["next"][0]["key"], "g");
    assert_eq!(pending["next"][0]["desc"], "to the top");
    press(&mut runtime, ch('g')).await;
    assert_eq!(eval(&runtime, "return top"), true);
    press(
        &mut runtime,
        KeyEvent::new(KeyCode::Char('G'), KeyModifiers::SHIFT),
    )
    .await;
    assert_eq!(eval(&runtime, "return bottom"), true);
    assert_eq!(
        runtime.surface.input.text, "",
        "a modal window swallows its keys"
    );
}

#[tokio::test]
async fn keymap_bindings_in_the_window_mode_apply_in_their_context() {
    let (_dir, mut runtime) = rig().await;
    run(
        &runtime,
        r#"
        rb.ui.action.register("t.win", function() via_keymap = true end)
        rb.ui.keymap.set("window", "x", "t.win", { context = "win:mine" })
        rb.ui.win.open({ name = "mine", render = function() return "" end })
        "#,
    );
    settle(&mut runtime).await;
    press(&mut runtime, ch('x')).await;
    settle(&mut runtime).await;
    assert_eq!(eval(&runtime, "return via_keymap"), true);
}

#[tokio::test]
async fn a_window_keymap_binding_wins_an_edit_key_from_the_field() {
    let (_dir, mut runtime) = rig().await;
    run(
        &runtime,
        r#"
        rb.ui.action.register("t.fieldkey", function() via_keymap = true end)
        id = rb.ui.win.open({ name = "keys", render = function()
          return { kind = "input", id = "f" } end })
        "#,
    );
    settle(&mut runtime).await;
    screen(&mut runtime, 80, 24);
    run(&runtime, r#"rb.ui.field.set(id, "f", "ab", 1)"#);
    // Without a binding, <C-k> kills to the end of the line.
    press(&mut runtime, ctrl('k')).await;
    assert_eq!(
        eval(&runtime, "return rb.ui.field.get(id, 'f')"),
        serde_json::json!({ "value": "a", "cursor": 1 })
    );
    // A `window` keymap binding in the window's context wins the edit key:
    // the binding runs and the field keeps its value.
    run(
        &runtime,
        r#"rb.ui.keymap.set("window", "<C-k>", "t.fieldkey", { context = "win:keys" })"#,
    );
    run(&runtime, r#"rb.ui.field.set(id, "f", "ab", 1)"#);
    press(&mut runtime, ctrl('k')).await;
    assert_eq!(eval(&runtime, "return via_keymap"), true);
    assert_eq!(
        eval(&runtime, "return rb.ui.field.get(id, 'f')"),
        serde_json::json!({ "value": "ab", "cursor": 1 }),
        "the field kept its value"
    );
}

#[tokio::test]
async fn on_key_hears_unbound_keys_and_a_non_modal_window_lets_them_through() {
    let (_dir, mut runtime) = rig().await;
    run(
        &runtime,
        r#"
        heard = {}
        rb.ui.win.open({ modal = false, render = function() return "" end,
          on_key = function(ctx, key, char)
            heard[#heard + 1] = key .. "/" .. tostring(char)
            return key == "z"
          end })
        "#,
    );
    settle(&mut runtime).await;
    runtime.surface.mode = "insert".into();
    press(&mut runtime, ch('z')).await;
    press(&mut runtime, ch('y')).await;
    press(&mut runtime, key(KeyCode::Down)).await;
    assert_eq!(
        eval(&runtime, "return heard"),
        serde_json::json!(["z/z", "y/y", "<Down>/nil"])
    );
    assert_eq!(
        runtime.surface.input.text, "y",
        "the key on_key left goes to the input"
    );
}

#[tokio::test]
async fn a_modal_window_swallows_unbound_keys_and_drops_a_paste() {
    let (_dir, mut runtime) = rig().await;
    run(
        &runtime,
        r#"rb.ui.win.open({ render = function() return "" end })"#,
    );
    settle(&mut runtime).await;
    press(&mut runtime, ch('q')).await;
    runtime.handle_paste("pasted").await.unwrap();
    assert_eq!(runtime.surface.input.text, "");
}

#[tokio::test]
async fn a_key_function_may_return_a_command_result_and_close_by_ctx() {
    let (_dir, mut runtime) = rig().await;
    run(
        &runtime,
        r#"rb.ui.win.open({ render = function() return "" end,
            keys = { s = function(ctx) rb.ui.input.set("SET_BY_KEY"); ctx.close() end } })"#,
    );
    settle(&mut runtime).await;
    press(&mut runtime, ch('s')).await;
    assert_eq!(runtime.surface.input.text, "SET_BY_KEY");
    assert_eq!(runtime.window_count(), 0);
}

// --- approval -------------------------------------------------------------------

#[tokio::test]
async fn an_approval_parks_focusable_windows_and_clips_the_rest_out_of_the_card() {
    let (_dir, mut runtime) = rig().await;
    run(
        &runtime,
        r#"
        renders = 0
        -- A side band beside the transcript and the card, where a window
        -- that is not focusable may still go during the review.
        rb.ui.panel.register("side", { render = function() return "" end })
        rb.ui.layout.replace("default", { root = { direction = "horizontal", children = {
          { direction = "vertical", grow = 1, children = {
            { panel = "transcript", grow = 1 }, { panel = "input", height = 5 } } },
          { panel = "side", width = 34 } } } })
        rb.ui.win.open({ width = "100%", height = "100%", border = "none",
          render = function() renders = renders + 1 return "PARKED_WIN" end,
          keys = { y = function() took = true end } })
        toast = rb.ui.win.open({ focusable = false, anchor = "NE", width = 30, height = 3,
          render = function() return "TOAST_WIN" end })
        "#,
    );
    settle(&mut runtime).await;
    assert!(screen(&mut runtime, 80, 24).contains("PARKED_WIN"));
    approve_pending(&mut runtime);
    let renders = eval(&runtime, "return renders");
    let shown = screen(&mut runtime, 80, 24);
    assert!(!shown.contains("PARKED_WIN"), "{shown}");
    assert_eq!(
        eval(&runtime, "return renders"),
        renders,
        "a parked window does not render"
    );
    assert!(
        shown.contains("TOAST_WIN"),
        "a non-focusable window still draws: {shown}"
    );
    // The rect under review: the card and the transcript that shows the call.
    let card = runtime.render_cache.areas["input"].union(runtime.render_cache.areas["transcript"]);
    let toast = eval(&runtime, "return rb.ui.win.info(toast).rect");
    let rect = Rect::new(
        toast["x"].as_u64().unwrap() as u16,
        toast["y"].as_u64().unwrap() as u16,
        toast["width"].as_u64().unwrap() as u16,
        toast["height"].as_u64().unwrap() as u16,
    );
    assert!(
        rect.intersection(card).is_empty(),
        "{rect:?} overlaps the card {card:?}"
    );
    runtime.handle_key(ch('y')).await.unwrap();
    assert_eq!(eval(&runtime, "return took"), serde_json::Value::Null);
    runtime.snapshot.approval.batch.clear();
    runtime.surface.mode = "insert".into();
    assert!(
        screen(&mut runtime, 80, 24).contains("PARKED_WIN"),
        "it comes back"
    );
}

#[tokio::test]
async fn the_window_layer_costs_nothing_while_an_approval_parks_every_window() {
    // Putting the approval cells back copies the card and the transcript:
    // only a frame that draws a window pays for it.
    let (_dir, mut runtime) = rig().await;
    assert!(!runtime.windows_will_draw(false), "no window");
    assert!(!runtime.windows_will_draw(true));
    run(
        &runtime,
        r#"main = rb.ui.win.open({ render = function() return "x" end })"#,
    );
    settle(&mut runtime).await;
    assert!(runtime.windows_will_draw(false));
    assert!(
        !runtime.windows_will_draw(true),
        "a focusable window is parked"
    );
    run(
        &runtime,
        r#"rb.ui.win.open({ focusable = false, render = function() return "t" end })"#,
    );
    settle(&mut runtime).await;
    assert!(
        runtime.windows_will_draw(true),
        "a window that takes no focus still draws"
    );
}

#[tokio::test]
async fn a_frame_with_no_window_still_publishes_the_frame_geometry() {
    // The window layer is skipped when no window draws; the mirrors are not.
    let (_dir, mut runtime) = rig().await;
    screen(&mut runtime, 90, 30);
    assert_eq!(
        eval(
            &runtime,
            "local s = rb.ui.screen() return { s.width, s.height }"
        ),
        serde_json::json!([90, 30])
    );
    let input = eval(&runtime, "return rb.ui.panel.rect('input')");
    assert!(input["width"].as_u64().unwrap() > 0, "{input}");
    screen(&mut runtime, 70, 20);
    assert_eq!(
        eval(&runtime, "return rb.ui.screen().width"),
        serde_json::json!(70)
    );
}

#[tokio::test]
async fn the_chrome_labels_follow_an_update_and_an_empty_title_leaves_no_gap() {
    // The title and footer are built when the spec is set, not each frame.
    let (_dir, mut runtime) = rig().await;
    run(
        &runtime,
        r#"w = rb.ui.win.open({ title = "", width = 20, height = 4, render = function() return "" end })"#,
    );
    settle(&mut runtime).await;
    let shown = screen(&mut runtime, 40, 12);
    assert!(shown.contains("╭──────────────────╮"), "{shown}");
    run(&runtime, r#"rb.ui.win.update(w, { title = "later" })"#);
    settle(&mut runtime).await;
    let shown = screen(&mut runtime, 40, 12);
    assert!(shown.contains("╭ later ──"), "{shown}");
}

// --- render cache ---------------------------------------------------------------

async fn cache_counts(redraw: &str) -> (u64, u64, u64, u64) {
    let (_dir, mut runtime) = rig().await;
    run(
        &runtime,
        &format!(
            r#"id = rb.ui.win.open({{ redraw = "{redraw}", width = 30, height = 5,
                render = function() return "CACHED" end }})"#
        ),
    );
    settle(&mut runtime).await;
    screen(&mut runtime, 80, 24);
    screen(&mut runtime, 80, 24);
    let idle = runtime.win_stats();
    runtime.notice("a new snapshot generation");
    screen(&mut runtime, 80, 24);
    let after_state = runtime.win_stats();
    run(&runtime, "rb.ui.win.redraw(id)");
    settle(&mut runtime).await;
    screen(&mut runtime, 80, 24);
    let after_redraw = runtime.win_stats();
    (
        idle.renders,
        idle.cache_hits,
        after_state.renders - idle.renders,
        after_redraw.renders - after_state.renders,
    )
}

#[tokio::test]
async fn the_redraw_modes_reuse_the_node_as_they_say() {
    // (renders over two idle frames, hits, renders on a new generation,
    // renders after redraw())
    assert_eq!(cache_counts("state").await, (1, 1, 1, 1));
    assert_eq!(cache_counts("manual").await, (1, 1, 0, 1));
    assert_eq!(cache_counts("frame").await, (2, 0, 1, 1));
}

#[tokio::test]
async fn a_handled_key_and_a_resize_render_again() {
    let (_dir, mut runtime) = rig().await;
    run(
        &runtime,
        r#"
        n, resized = 0, 0
        rb.ui.win.open({ redraw = "manual", width = "50%", height = 5,
          render = function(ctx) n = n + 1 seen = resized return "N" .. n end,
          keys = { j = function() end },
          on_resize = function(ctx) resized = ctx.area.width end })
        "#,
    );
    settle(&mut runtime).await;
    screen(&mut runtime, 80, 24);
    press(&mut runtime, ch('j')).await;
    assert!(screen(&mut runtime, 80, 24).contains("N2"));
    assert!(screen(&mut runtime, 100, 24).contains("N3"));
    assert_eq!(eval(&runtime, "return resized"), 48);
    assert_eq!(
        eval(&runtime, "return seen"),
        48,
        "on_resize runs before the render of the new size"
    );
    assert!(
        screen(&mut runtime, 100, 24).contains("N3"),
        "one render for the resize"
    );
}

#[tokio::test]
async fn a_render_over_budget_shows_an_error_card_and_the_window_still_closes() {
    let (_dir, mut runtime) = rig().await;
    runtime.lua.set_budget(crate::lua::UiLuaBudget {
        panel_render_ms: 30,
        ..Default::default()
    });
    run(
        &runtime,
        r#"rb.ui.win.open({ width = 60, height = 8, render = function() while true do end end })"#,
    );
    settle(&mut runtime).await;
    let shown = screen(&mut runtime, 80, 24);
    assert!(shown.contains("renderer error"), "{shown}");
    let errors = runtime
        .diagnostics
        .all()
        .iter()
        .filter(|d| d.message.contains("render of window"))
        .count();
    assert_eq!(errors, 1);
    screen(&mut runtime, 80, 24);
    press(&mut runtime, key(KeyCode::Esc)).await;
    // The render's failure is a message now: its toast holds the band until
    // its own deadline. Take the messages down, and nothing is left.
    run(&runtime, r#"rb.ui.msg.dismiss()"#);
    settle(&mut runtime).await;
    assert_eq!(runtime.window_count(), 0);
}

#[tokio::test]
async fn fit_takes_the_node_size_plus_chrome() {
    let (_dir, mut runtime) = rig().await;
    run(
        &runtime,
        r#"id = rb.ui.win.open({ width = "fit", height = "fit", padding = { 0, 1 },
            render = function(ctx) return "one\ntwo two\nthree" end })"#,
    );
    settle(&mut runtime).await;
    screen(&mut runtime, 80, 24);
    let rect = eval(&runtime, "return rb.ui.win.info(id).rect");
    assert_eq!(rect["width"], 7 + 2 + 2);
    assert_eq!(rect["height"], 3 + 2);
}

#[tokio::test]
async fn a_dock_takes_rows_from_the_layout_and_yields_to_an_approval() {
    let (_dir, mut runtime) = rig().await;
    run(
        &runtime,
        r#"id = rb.ui.win.open({ dock = "bottom", height = 6, border = "horizontal",
            enter = false, render = function() return "DOCKED" end })"#,
    );
    settle(&mut runtime).await;
    let shown = screen(&mut runtime, 80, 24);
    assert!(shown.contains("DOCKED"), "{shown}");
    let rect = eval(&runtime, "return rb.ui.win.info(id).rect");
    assert_eq!(rect["y"], 18);
    let input = runtime.render_cache.areas.get("input").copied().unwrap();
    assert!(input.bottom() <= 18, "the layout lost the rows: {input:?}");
    approve_pending(&mut runtime);
    let shown = screen(&mut runtime, 80, 24);
    assert!(!shown.contains("DOCKED"), "{shown}");
}

// --- mirrors --------------------------------------------------------------------

#[tokio::test]
async fn screen_cursor_and_panel_rects_read_the_last_frame() {
    let (_dir, mut runtime) = rig().await;
    screen(&mut runtime, 90, 30);
    assert_eq!(
        eval(&runtime, "return rb.ui.screen()"),
        serde_json::json!({"width": 90, "height": 30})
    );
    let input = eval(&runtime, "return rb.ui.panel.rect('input')");
    assert_eq!(input["width"], 90);
    assert_eq!(
        eval(&runtime, "return rb.ui.panel.rect('nope')"),
        serde_json::Value::Null
    );
    let cursor = eval(&runtime, "return rb.ui.cursor_pos()");
    let (y, h) = (
        input["y"].as_u64().unwrap(),
        input["height"].as_u64().unwrap(),
    );
    let cy = cursor["y"].as_u64().unwrap();
    assert!((y..y + h).contains(&cy), "{cursor} inside {input}");
}

#[tokio::test]
async fn a_window_relative_to_the_cursor_sits_under_it() {
    let (_dir, mut runtime) = rig().await;
    screen(&mut runtime, 80, 24);
    run(
        &runtime,
        r#"id = rb.ui.win.open({ relative = "cursor", anchor = "SW", at = "NW", width = 20,
            height = 3, enter = false, render = function() return "POPUP" end })"#,
    );
    settle(&mut runtime).await;
    screen(&mut runtime, 80, 24);
    let cursor = eval(&runtime, "return rb.ui.cursor_pos()");
    let rect = eval(&runtime, "return rb.ui.win.info(id).rect");
    assert_eq!(
        rect["y"].as_u64().unwrap() + 3,
        cursor["y"].as_u64().unwrap(),
        "the popup's bottom sits on the cursor row"
    );
}

// --- timers ---------------------------------------------------------------------

#[tokio::test]
async fn defer_wakes_the_loop_at_its_time_and_cancel_stops_it() {
    let (_dir, mut runtime) = rig().await;
    runtime.lua_ui.freeze_clock();
    let start = runtime.ui_now();
    run(
        &runtime,
        r#"
        fired = {}
        t1 = rb.ui.defer(500, function() fired[#fired + 1] = "t1" end)
        t2 = rb.ui.defer(800, function() fired[#fired + 1] = "t2" end)
        "#,
    );
    settle(&mut runtime).await;
    assert_eq!(
        runtime.lua_ui.next_wake(),
        Some(start + Duration::from_millis(500)),
        "the loop wakes for the first timer, no sooner"
    );
    runtime.advance_clocks(499);
    settle(&mut runtime).await;
    assert_eq!(eval(&runtime, "return #fired"), 0);
    runtime.advance_clocks(1);
    settle(&mut runtime).await;
    assert_eq!(eval(&runtime, "return fired"), serde_json::json!(["t1"]));
    assert_eq!(eval(&runtime, "return t1:pending()"), false);
    assert_eq!(eval(&runtime, "return t2:cancel()"), true);
    assert_eq!(eval(&runtime, "return t2:cancel()"), false);
    runtime.advance_clocks(1_000);
    settle(&mut runtime).await;
    assert_eq!(eval(&runtime, "return fired"), serde_json::json!(["t1"]));
    assert_eq!(runtime.lua_ui.next_wake(), None, "nothing left to wake for");
}

#[tokio::test]
async fn schedule_runs_before_the_next_frame_and_a_failure_is_reported_once() {
    let (_dir, mut runtime) = rig().await;
    runtime.lua_ui.freeze_clock();
    run(
        &runtime,
        r#"
        rb.ui.schedule(function() scheduled = true end)
        for _ = 1, 2 do rb.ui.schedule(function() error("timer boom") end) end
        "#,
    );
    settle(&mut runtime).await;
    assert_eq!(eval(&runtime, "return scheduled"), true);
    let reported = runtime
        .diagnostics
        .all()
        .iter()
        .filter(|d| d.message.contains("timer boom"))
        .count();
    assert_eq!(reported, 1);
    let message = fails(&runtime, "rb.ui.defer(-1, function() end)");
    assert!(message.contains("rb.ui.defer"), "{message}");
}

#[tokio::test]
async fn a_schedule_from_a_timer_waits_a_frame_instead_of_spinning() {
    // Regression: a 0 ms timer armed from a timer callback was due at once,
    // so the loop ran it again and again without drawing.
    let (_dir, mut runtime) = rig().await;
    runtime.lua_ui.freeze_clock();
    let start = runtime.ui_now();
    run(
        &runtime,
        r#"
        ticks = 0
        local function again() ticks = ticks + 1 rb.ui.schedule(again) end
        rb.ui.schedule(again)
        "#,
    );
    settle(&mut runtime).await;
    assert_eq!(eval(&runtime, "return ticks"), 1);
    settle(&mut runtime).await;
    assert_eq!(
        eval(&runtime, "return ticks"),
        1,
        "not again on the same clock"
    );
    let pace = runtime.timing().redraw_pace;
    assert_eq!(runtime.lua_ui.next_wake(), Some(start + pace));
    runtime.advance_clocks(pace.as_millis() as u64);
    settle(&mut runtime).await;
    assert_eq!(eval(&runtime, "return ticks"), 2);
}

#[tokio::test]
async fn refresh_ms_renders_a_state_window_again_on_its_clock() {
    let (_dir, mut runtime) = rig().await;
    runtime.lua_ui.freeze_clock();
    run(
        &runtime,
        r#"n = 0
        rb.ui.win.open({ refresh_ms = 200, width = 20, height = 3,
          render = function() n = n + 1 return "R" .. n end })"#,
    );
    settle(&mut runtime).await;
    screen(&mut runtime, 80, 24);
    screen(&mut runtime, 80, 24);
    assert_eq!(eval(&runtime, "return n"), 1);
    runtime.advance_clocks(200);
    settle(&mut runtime).await;
    assert!(screen(&mut runtime, 80, 24).contains("R2"));
}

#[tokio::test]
async fn a_rebuilt_vm_drops_windows_and_timers() {
    let (_dir, mut runtime) = rig().await;
    run(
        &runtime,
        r#"rb.ui.win.open({ render = function() return "" end })"#,
    );
    settle(&mut runtime).await;
    assert_eq!(runtime.window_count(), 1);
    runtime.lua_ui.host_replaced();
    assert_eq!(runtime.window_count(), 0);
    assert_eq!(runtime.focused_window(), None);
}

#[tokio::test]
async fn a_window_whose_target_is_gone_takes_no_keys() {
    let (_dir, mut runtime) = rig().await;
    run(
        &runtime,
        r#"id = rb.ui.win.open({ relative = { panel = "nowhere" }, width = 10, height = 3,
            render = function() return "LOST" end })"#,
    );
    settle(&mut runtime).await;
    assert!(!screen(&mut runtime, 80, 24).contains("LOST"));
    assert_eq!(eval(&runtime, "return rb.ui.win.info(id).visible"), false);
    runtime.surface.mode = "insert".into();
    press(&mut runtime, ch('k')).await;
    assert_eq!(runtime.surface.input.text, "k");
}

#[tokio::test]
async fn close_leaves_the_mirror_at_once_and_on_key_may_return_a_command_result() {
    let (_dir, mut runtime) = rig().await;
    run(
        &runtime,
        r#"id = rb.ui.win.open({ render = function() return "" end,
            on_key = function(ctx, key)
              return { kind = "notice", text = "ON_KEY_RESULT " .. key }
            end })"#,
    );
    settle(&mut runtime).await;
    press(&mut runtime, ch('w')).await;
    let notices = runtime
        .snapshot
        .transcript
        .messages
        .iter()
        .map(|m| format!("{m:?}"))
        .collect::<String>();
    assert!(notices.contains("ON_KEY_RESULT w"), "{notices}");
    run(&runtime, "rb.ui.win.close(id)");
    assert_eq!(
        eval(&runtime, "return rb.ui.win.info(id)"),
        serde_json::Value::Null
    );
    assert_eq!(eval(&runtime, "return #rb.ui.win.list()"), 0);
}

#[tokio::test]
async fn a_timer_that_closes_a_window_shows_on_the_same_frame() {
    let (_dir, mut runtime) = rig().await;
    runtime.lua_ui.freeze_clock();
    run(
        &runtime,
        r#"id = rb.ui.win.open({ width = 20, height = 3, render = function() return "TIMED" end })
        rb.ui.defer(100, function() rb.ui.win.close(id) end)"#,
    );
    settle(&mut runtime).await;
    assert!(screen(&mut runtime, 80, 24).contains("TIMED"));
    runtime.advance_clocks(100);
    assert_eq!(runtime.window_count(), 0);
    assert!(!screen(&mut runtime, 80, 24).contains("TIMED"));
}

#[tokio::test]
async fn diagnostics_reads_the_runtime_list_at_the_call() {
    let (_dir, mut runtime) = rig().await;
    run(
        &runtime,
        r#"rb.ui.win.open({ width = 20, height = 3, render = function() error("DIAG_BOOM") end })"#,
    );
    settle(&mut runtime).await;
    screen(&mut runtime, 80, 24);
    runtime.before_lua();
    let rows = eval(
        &runtime,
        r#"local out = {}
        for _, d in ipairs(rb.ui.diagnostics()) do
          if d.message:find("DIAG_BOOM", 1, true) then out[#out + 1] = d end
        end
        return out"#,
    );
    assert_eq!(rows.as_array().map(Vec::len), Some(1), "{rows}");
    assert_eq!(rows[0]["severity"], "error");
    assert_eq!(rows[0]["kind"], "callback_error");
}

#[tokio::test]
async fn at_follows_anchor_until_a_call_names_it() {
    let (_dir, mut runtime) = rig().await;
    run(
        &runtime,
        r#"id = rb.ui.win.open({ anchor = "SE", row = -1, col = -1, width = 20, height = 5,
            render = function() return "" end })"#,
    );
    settle(&mut runtime).await;
    screen(&mut runtime, 80, 24);
    let rect = eval(&runtime, "return rb.ui.win.info(id).rect");
    assert_eq!(
        rect,
        serde_json::json!({ "x": 59, "y": 18, "width": 20, "height": 5 })
    );
    run(
        &runtime,
        r#"rb.ui.win.update(id, { at = "C", row = 0, col = 0 })"#,
    );
    settle(&mut runtime).await;
    screen(&mut runtime, 80, 24);
    let rect = eval(&runtime, "return rb.ui.win.info(id).rect");
    assert_eq!(
        rect,
        serde_json::json!({ "x": 20, "y": 7, "width": 20, "height": 5 })
    );
}

#[tokio::test]
async fn a_theme_change_renders_every_window_once() {
    let (_dir, mut runtime) = rig().await;
    run(
        &runtime,
        r#"n = 0
           g0 = rb.ui.theme.generation()
           rb.ui.win.open({ redraw = "manual", render = function() n = n + 1 return "x" end })"#,
    );
    settle(&mut runtime).await;
    screen(&mut runtime, 80, 24);
    screen(&mut runtime, 80, 24);
    assert_eq!(eval(&runtime, "return n"), 1);
    run(&runtime, r#"rb.ui.theme.set_theme("one-light")"#);
    assert_eq!(eval(&runtime, "return rb.ui.theme.generation() > g0"), true);
    screen(&mut runtime, 80, 24);
    screen(&mut runtime, 80, 24);
    assert_eq!(eval(&runtime, "return n"), 2);
}
