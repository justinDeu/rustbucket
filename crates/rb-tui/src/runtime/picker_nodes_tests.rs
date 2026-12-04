//! `rb.ui.picker.open({ render = "nodes" })` and the `picker_query`,
//! `picker_list` and `picker_preview` render nodes: the picker paints
//! inside a `rb.ui.win` window, takes its keys while that window has
//! focus, and closes with it.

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

fn eval(runtime: &TuiRuntime, source: &str) -> serde_json::Value {
    runtime.lua.eval_json(source).expect(source)
}

fn overlay_ids(runtime: &TuiRuntime) -> Vec<String> {
    runtime
        .lua_ui
        .overlays
        .iter()
        .map(|o| o.spec.id.clone())
        .collect()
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

/// Pump the effects and draw one frame, as the loop does between a Lua
/// call and the user's next key. The frame matters: a picker's render nodes
/// bind it to the window that painted them, which is where its keys go.
async fn settle(runtime: &mut TuiRuntime) {
    runtime.pump_ui_effects().await.expect("pump");
    let _ = screen(runtime, 100, 30);
}

async fn press(runtime: &mut TuiRuntime, event: KeyEvent) {
    runtime.handle_key(event).await.expect("key");
    settle(runtime).await;
}

async fn typed(runtime: &mut TuiRuntime, text: &str) {
    for c in text.chars() {
        press(runtime, ch(c)).await;
    }
}

/// A nodes-mode fruit picker and a window that shows its query line and
/// its list. `extra` is appended to the picker spec.
const HOSTED: &str = r#"
    picked = nil
    cancelled = nil
    pid = rb.ui.picker.open({
      title = "Fruit",
      items = {
        { label = "apple", detail = "red", value = { id = 1 } },
        { label = "apricot", detail = "orange", value = { id = 2 } },
        { label = "banana", detail = "yellow", value = { id = 3 }, icon = "*" },
        { label = "blueberry" },
      },
      render = "nodes",
      on_select = function(item, ctx) picked = item; picked_ctx = ctx end,
      on_cancel = function(ctx) cancelled = ctx.query end,
    })
    rb.ui.win.open({ title = "PICK WIN", width = 40, height = 10,
      render = function(ctx)
        return { kind = "vstack", children = {
          { kind = "picker_query", picker = pid },
          { kind = "picker_list", picker = pid },
        } }
      end })
"#;

#[tokio::test]
async fn a_nodes_picker_paints_through_its_window_and_not_its_own_box() {
    let (_dir, mut runtime) = rig().await;
    run(&runtime, HOSTED);
    settle(&mut runtime).await;
    let shown = screen(&mut runtime, 100, 30);
    for want in ["PICK WIN", "4/4", "apple", "banana", "yellow", "blueberry"] {
        assert!(shown.contains(want), "{want}: {shown}");
    }
    // No box of its own: the picker's title and its footer hints are the
    // native chrome's, and neither is drawn.
    assert!(!shown.contains("Fruit"), "no native title: {shown}");
    assert!(!shown.contains("choose"), "no native footer: {shown}");
    // The query line paints with its cursor block, in the buffer.
    let first_row = shown.lines().find(|l| l.contains("4/4")).unwrap();
    assert!(
        first_row.contains("\u{203a}"),
        "the query prefix: {first_row}"
    );
    // The selection marks the first entry.
    assert!(shown.contains("\u{203a} apple"), "{shown}");
    assert!(shown.contains("  apricot"), "{shown}");
}

#[tokio::test]
async fn typing_filters_a_nodes_picker_and_moves_its_selection() {
    let (_dir, mut runtime) = rig().await;
    run(&runtime, HOSTED);
    settle(&mut runtime).await;
    typed(&mut runtime, "ban").await;
    let shown = screen(&mut runtime, 100, 30);
    assert!(shown.contains("banana"), "{shown}");
    assert!(shown.contains("1/4"), "{shown}");
    assert!(!shown.contains("apple"), "{shown}");
    assert!(!runtime.lua_overlay_open(), "a nodes picker parks no keys");
    // The selection moves over what is shown.
    press(&mut runtime, key(KeyCode::Backspace)).await; // "ba" keeps banana only
    press(&mut runtime, key(KeyCode::Down)).await;
    press(&mut runtime, key(KeyCode::Down)).await;
    let shown = screen(&mut runtime, 100, 30);
    assert!(shown.contains("\u{203a} * banana"), "{shown}");
}

#[tokio::test]
async fn the_selection_moves_through_the_whole_list() {
    let (_dir, mut runtime) = rig().await;
    run(&runtime, HOSTED);
    settle(&mut runtime).await;
    press(&mut runtime, key(KeyCode::Down)).await;
    press(&mut runtime, key(KeyCode::Down)).await;
    let shown = screen(&mut runtime, 100, 30);
    assert!(shown.contains("\u{203a} * banana"), "{shown}");
    assert!(!shown.contains("\u{203a} apple"), "{shown}");
    assert!(shown.contains("  apricot"), "{shown}");
    press(&mut runtime, key(KeyCode::Up)).await;
    assert!(screen(&mut runtime, 100, 30).contains("\u{203a} apricot"));
    // End lands on the last entry, Home on the first.
    press(&mut runtime, key(KeyCode::End)).await;
    assert!(screen(&mut runtime, 100, 30).contains("\u{203a} blueberry"));
    press(&mut runtime, key(KeyCode::Home)).await;
    assert!(screen(&mut runtime, 100, 30).contains("\u{203a} apple"));
}

#[tokio::test]
async fn enter_selects_from_a_nodes_picker_and_esc_cancels_it() {
    let (_dir, mut runtime) = rig().await;
    run(&runtime, HOSTED);
    settle(&mut runtime).await;
    typed(&mut runtime, "ban").await;
    press(&mut runtime, key(KeyCode::Enter)).await;
    assert!(overlay_ids(&runtime).is_empty(), "the picker closed");
    let picked: serde_json::Value = eval(&runtime, "return picked");
    assert_eq!(picked["label"], "banana");
    assert_eq!(picked["value"]["id"], 3);
    assert_eq!(eval(&runtime, "return picked_ctx.query"), "ban");
    assert_eq!(
        eval(&runtime, "return #rb.ui.win.list()"),
        1,
        "the window stays"
    );
    // What closed shows nothing: the nodes of a picker that is not open
    // paint nothing.
    let shown = screen(&mut runtime, 100, 30);
    assert!(shown.contains("PICK WIN"), "{shown}");
    assert!(!shown.contains("banana"), "{shown}");

    // Again, and Esc cancels the picker but not the window.
    run(&runtime, HOSTED);
    settle(&mut runtime).await;
    typed(&mut runtime, "bl").await;
    press(&mut runtime, key(KeyCode::Esc)).await;
    assert!(overlay_ids(&runtime).is_empty());
    assert_eq!(eval(&runtime, "return cancelled"), "bl");
    assert_eq!(
        eval(&runtime, "return #rb.ui.win.list()"),
        2,
        "the windows stay"
    );
}

#[tokio::test]
async fn closing_the_window_cancels_the_picker_it_hosts() {
    let (_dir, mut runtime) = rig().await;
    run(&runtime, HOSTED);
    settle(&mut runtime).await;
    typed(&mut runtime, "ap").await;
    run(&runtime, "rb.ui.win.close(rb.ui.win.list()[1].id)");
    settle(&mut runtime).await;
    assert!(overlay_ids(&runtime).is_empty(), "the picker closed");
    assert_eq!(eval(&runtime, "return cancelled"), "ap");
    assert_eq!(eval(&runtime, "return #rb.ui.win.list()"), 0);

    // Ctrl-C reaches the picker first (the window is focused, so the
    // picker has its keys): it cancels, and the window stays.
    run(&runtime, HOSTED);
    settle(&mut runtime).await;
    press(&mut runtime, ctrl('c')).await;
    assert!(overlay_ids(&runtime).is_empty(), "the picker closed");
    assert_eq!(eval(&runtime, "return cancelled"), "");
    assert_eq!(
        eval(&runtime, "return #rb.ui.win.list()"),
        1,
        "the window outlives the picker"
    );
    // A second Ctrl-C closes the window, and nothing is left hosted.
    press(&mut runtime, ctrl('c')).await;
    assert_eq!(eval(&runtime, "return #rb.ui.win.list()"), 0);
}

#[tokio::test]
async fn the_window_takes_its_keys_back_when_it_hosts_no_picker_node() {
    let (_dir, mut runtime) = rig().await;
    // The window renders other content: the picker is open in nodes mode
    // but nobody paints it, so it takes no keys. The window is not modal,
    // so a key it does not bind passes to the input — where it lands, not
    // in the picker's query.
    run(
        &runtime,
        r#"
        rb.ui.win.open({ title = "PLAIN", width = 30, height = 5, modal = false,
          render = function() return "PLAIN BODY" end })
        rb.ui.picker.open({
          title = "Unhosted", render = "nodes",
          items = { { label = "apple" }, { label = "apricot" } },
          on_select = function() picked = true end,
        })
        "#,
    );
    settle(&mut runtime).await;
    assert!(!runtime.lua_overlay_open());
    runtime.surface.mode = "insert".into();
    press(&mut runtime, ch('x')).await;
    assert_eq!(runtime.surface.input.text, "x", "typing reached the input");
}

#[tokio::test]
async fn a_nodes_picker_over_a_window_with_keys_takes_them() {
    let (_dir, mut runtime) = rig().await;
    run(
        &runtime,
        r#"
        x_hit = false
        picked = nil
        picked_id = rb.ui.picker.open({
          title = "Hosted", render = "nodes",
          items = { { label = "apple" }, { label = "apricot" } },
          on_select = function(item) picked = item.label end,
        })
        rb.ui.win.open({ title = "KEYED", width = 30, height = 8,
          keys = { x = function() x_hit = true end },
          render = function()
            return { kind = "picker_list", picker = picked_id }
          end })
        "#,
    );
    settle(&mut runtime).await;
    press(&mut runtime, ch('x')).await;
    assert_eq!(
        eval(&runtime, "return x_hit"),
        serde_json::json!(false),
        "the picker took the key"
    );
    // The x landed in the picker's query and filtered the list.
    let shown = screen(&mut runtime, 100, 30);
    assert!(shown.contains("No matches."), "nothing matches x: {shown}");
    press(&mut runtime, key(KeyCode::Backspace)).await;
    press(&mut runtime, key(KeyCode::Enter)).await;
    assert_eq!(eval(&runtime, "return picked"), "apple");
    // The window has its keys again.
    press(&mut runtime, ch('x')).await;
    assert_eq!(eval(&runtime, "return x_hit"), true);
}

#[tokio::test]
async fn on_highlight_hears_of_a_nodes_picker_moves() {
    let (_dir, mut runtime) = rig().await;
    run(
        &runtime,
        r#"
        heard = {}
        local pid = rb.ui.picker.open({
          title = "Fruit", render = "nodes",
          items = { { label = "apple" }, { label = "banana" } },
          on_select = function() end,
          on_highlight = function(item) heard[#heard + 1] = item.label end,
        })
        rb.ui.win.open({ width = 30, height = 8,
          render = function()
            return { kind = "picker_list", picker = pid }
          end })
        "#,
    );
    settle(&mut runtime).await;
    assert!(runtime.lua_ui.next_wake().is_some(), "the pause is armed");
    runtime.expire_picker_pauses();
    assert_eq!(eval(&runtime, "return heard"), serde_json::json!(["apple"]));
    press(&mut runtime, key(KeyCode::Down)).await;
    runtime.expire_picker_pauses();
    assert_eq!(
        eval(&runtime, "return heard"),
        serde_json::json!(["apple", "banana"])
    );
}

#[tokio::test]
async fn a_preview_node_paints_the_highlighted_entrys_preview() {
    let (_dir, mut runtime) = rig().await;
    run(
        &runtime,
        r#"
        local pid = rb.ui.picker.open({
          title = "Fruit", render = "nodes",
          items = { { label = "apple", value = "A" }, { label = "banana", value = "B" } },
          preview = function(item) return { kind = "text", text = "PREVIEW " .. item.label } end,
          on_select = function() end,
        })
        rb.ui.win.open({ width = 44, height = 10,
          render = function()
            return { kind = "hstack", children = {
              { kind = "picker_list", picker = pid },
              { kind = "picker_preview", picker = pid },
            } }
          end })
        "#,
    );
    settle(&mut runtime).await;
    // The preview needs a frame to be asked for and another to be shown.
    let mut shown = screen(&mut runtime, 100, 30);
    if !shown.contains("PREVIEW apple") {
        shown = screen(&mut runtime, 100, 30);
    }
    assert!(shown.contains("PREVIEW apple"), "{shown}");
    press(&mut runtime, key(KeyCode::Down)).await;
    let shown = screen(&mut runtime, 100, 30);
    assert!(shown.contains("PREVIEW banana"), "{shown}");
    assert!(!shown.contains("PREVIEW apple"), "{shown}");
}

#[tokio::test]
async fn sections_and_marks_paint_in_a_nodes_list_as_in_the_native_one() {
    let (_dir, mut runtime) = rig().await;
    run(
        &runtime,
        r#"
        local pid = rb.ui.picker.open({
          title = "Menu", render = "nodes", multi = true,
          items = {
            { label = "apple", section = "Fruit" },
            { label = "banana", section = "Fruit" },
            { label = "carrot", section = "Veg" },
          },
          on_select = function(items) picked = #items end,
        })
        rb.ui.win.open({ width = 40, height = 12,
          render = function()
            return { kind = "picker_list", picker = pid }
          end })
        "#,
    );
    settle(&mut runtime).await;
    let shown = screen(&mut runtime, 100, 30);
    assert!(shown.contains(" Fruit"), "the section heading: {shown}");
    assert!(shown.contains(" Veg"), "{shown}");
    assert!(shown.contains("[ ] apple"), "the multi mark: {shown}");
    // Tab marks and moves.
    press(&mut runtime, key(KeyCode::Tab)).await;
    let shown = screen(&mut runtime, 100, 30);
    assert!(shown.contains("[x] apple"), "{shown}");
    assert!(shown.contains("\u{203a} [ ] banana"), "{shown}");
    press(&mut runtime, key(KeyCode::Enter)).await;
    assert_eq!(eval(&runtime, "return picked"), 1);
}

#[tokio::test]
async fn a_nodes_list_shows_its_items_error_and_clears_it() {
    let (_dir, mut runtime) = rig().await;
    run(
        &runtime,
        r#"
        local pid = rb.ui.picker.open({
          title = "Broken", render = "nodes",
          items = function(query)
            if query == "" then error("boom") end
            return { { label = "apricot" } }
          end,
          on_select = function() end,
        })
        rb.ui.win.open({ width = 40, height = 10,
          render = function()
            return { kind = "picker_list", picker = pid }
          end })
        "#,
    );
    settle(&mut runtime).await;
    // The failure also reaches the user as a message of the msg pipeline,
    // which stays up on its own timer. Take it down to see the list alone.
    let shown = screen(&mut runtime, 100, 30);
    assert!(shown.contains("picker items"), "{shown}");
    run(&runtime, "rb.ui.msg.dismiss()");
    settle(&mut runtime).await;
    let shown = screen(&mut runtime, 100, 30);
    assert!(shown.contains("boom"), "{shown}");
    // The error clears when the source answers again.
    typed(&mut runtime, "a").await;
    runtime.expire_picker_pauses();
    let shown = screen(&mut runtime, 100, 30);
    assert!(shown.contains("apricot"), "{shown}");
    assert!(!shown.contains("boom"), "{shown}");
    // Back to the empty query: the source fails again, and the list says so.
    press(&mut runtime, key(KeyCode::Backspace)).await;
    runtime.expire_picker_pauses();
    assert!(screen(&mut runtime, 100, 30).contains("boom"));
}

#[tokio::test]
async fn pasting_into_a_nodes_picker_lands_in_its_query() {
    let (_dir, mut runtime) = rig().await;
    run(&runtime, HOSTED);
    settle(&mut runtime).await;
    runtime.handle_paste("an").await.unwrap();
    settle(&mut runtime).await;
    let shown = screen(&mut runtime, 100, 30);
    assert!(
        shown.contains("2/4"),
        "banana and apricot (orange) match: {shown}"
    );
    assert!(shown.contains("banana"), "{shown}");
    assert!(!shown.contains("apple"), "{shown}");
    assert_eq!(
        runtime.surface.input.text, "",
        "nothing leaked to the input"
    );
}

#[tokio::test]
async fn the_render_field_parses_strictly() {
    let (_dir, runtime) = rig().await;
    let bad = [
        (
            r#"rb.ui.picker.open({ title = "T", items = {}, on_select = function() end,
                render = "box" })"#,
            "render must be native or nodes",
        ),
        (
            r#"rb.ui.picker.open({ title = "T", items = {}, on_select = function() end,
                render = 3 })"#,
            "field 'render'",
        ),
    ];
    for (source, want) in bad {
        let e = runtime
            .lua
            .raw()
            .load(source)
            .exec()
            .expect_err(source)
            .to_string();
        assert!(e.contains(want), "{source}: {e}");
    }
}

/// The node `source` is parsed as the host parses a panel's result.
fn node_error(source: &str) -> String {
    let lua = mlua::Lua::new();
    let value: mlua::Value = lua
        .load(format!("return {source}"))
        .eval()
        .expect("the chunk runs");
    crate::lua::render_node_from_lua_value(value)
        .expect_err(source)
        .to_string()
}

// --- the mode a hosted picker reports ---------------------------------------

#[tokio::test]
async fn a_hosted_picker_window_reports_the_picker_mode_without_taking_it() {
    let (_dir, mut runtime) = rig().await;
    run(&runtime, HOSTED);
    settle(&mut runtime).await;
    // The window that hosts the picker holds the keyboard: the panels and
    // the cursor see the picker mode, while the surface's own mode — what
    // the keys of the session decide on — stays what it was.
    assert_eq!(runtime.surface.mode, "normal");
    assert!(
        runtime.picker_window_focused(),
        "the picker window is on top"
    );
    assert_eq!(runtime.reported_mode(), "picker");
    let shape = {
        let options = runtime.lua.registries.options.lock().unwrap();
        options.input.cursor.picker
    };
    let style = runtime.input_cursor_style().expect("a cursor style");
    assert_eq!(style.shape, shape, "the cursor takes the picker shape");
    // Esc ends the picker; the window stays and hosts nothing, so the mode
    // the frame reports is the surface's own again.
    press(&mut runtime, key(KeyCode::Esc)).await;
    assert_eq!(
        eval(&runtime, "return #rb.ui.win.list()"),
        1,
        "the window stays"
    );
    assert!(!runtime.picker_window_focused());
    assert_eq!(runtime.reported_mode(), "normal");
}

#[tokio::test]
async fn an_approval_draws_over_a_hosted_picker_and_takes_its_keys() {
    let (_dir, mut runtime) = rig().await;
    run(&runtime, HOSTED);
    settle(&mut runtime).await;
    assert!(runtime.picker_window_focused());
    // An approval lands while the picker is up.
    runtime.surface.mode = "approval".into();
    runtime
        .snapshot
        .approval
        .batch
        .push(crate::state::ApprovalRequestView {
            approval_id: "pending".into(),
            tool_name: "shell".into(),
            ..Default::default()
        });
    assert!(!runtime.picker_window_focused(), "the approval parks it");
    assert!(runtime.hosted_picker_with_keys().is_none());
    assert_eq!(runtime.reported_mode(), "approval");
    // The keys go to the approval, not the picker's query.
    press(&mut runtime, ch('y')).await;
    assert_eq!(
        runtime.lua_ui.overlays[0].query, "",
        "the typing never reached the picker"
    );
    // Neither the window nor the picker closed.
    assert_eq!(eval(&runtime, "return #rb.ui.win.list()"), 1);
    assert_eq!(overlay_ids(&runtime).len(), 1);
    // The approval answered, the mode is back, and the picker has its keys.
    runtime.snapshot.approval.batch.clear();
    runtime.surface.mode = "normal".into();
    settle(&mut runtime).await;
    assert!(runtime.picker_window_focused());
    typed(&mut runtime, "ban").await;
    assert_eq!(runtime.lua_ui.overlays[0].query, "ban");
}

#[tokio::test]
async fn a_turn_that_finishes_never_closes_a_hosted_picker_window() {
    let (_dir, mut runtime) = rig().await;
    run(&runtime, HOSTED);
    settle(&mut runtime).await;
    // A turn ends under the open picker.
    runtime.surface.waiting_since = Some(Instant::now());
    runtime.snapshot.transcript.streaming.waiting = true;
    runtime
        .handle_server_event(ServerEvent::TurnReady {
            session_id: "s-1".into(),
        })
        .await
        .unwrap();
    assert!(runtime.surface.waiting_since.is_none(), "the turn ended");
    assert_eq!(
        eval(&runtime, "return #rb.ui.win.list()"),
        1,
        "the window stays"
    );
    assert_eq!(overlay_ids(&runtime).len(), 1, "the picker stays");
    assert!(runtime.picker_window_focused(), "and it holds the keyboard");
    typed(&mut runtime, "ban").await;
    assert_eq!(runtime.lua_ui.overlays[0].query, "ban");
}

#[test]
fn the_picker_nodes_parse_strictly() {
    let bad = [
        (
            r#"{ kind = "picker_query" }"#,
            "picker render node needs a `picker`",
        ),
        (
            r#"{ kind = "picker_list", picker = "p", bogus = 1 }"#,
            "unknown field \"bogus\"",
        ),
        (
            r#"{ kind = "picker_preview", picker = 3 }"#,
            "`picker` must be a string",
        ),
        (
            r#"{ kind = "picker_query", picker = "" }"#,
            "must be 1 to 64 bytes",
        ),
    ];
    for (source, want) in bad {
        let e = node_error(source);
        assert!(e.contains(want), "{source}: {e}");
    }
    // A well-formed node parses.
    let lua = mlua::Lua::new();
    let value: mlua::Value = lua
        .load(r#"return { kind = "picker_list", id = "l", picker = "picker-1" }"#)
        .eval()
        .unwrap();
    let node = crate::lua::render_node_from_lua_value(value).unwrap();
    assert_eq!(
        node,
        RenderNode::PickerList(crate::render_tree::PickerNode {
            id: Some("l".into()),
            picker: "picker-1".into(),
        })
    );
}
