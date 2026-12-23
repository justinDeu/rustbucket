use super::*;
use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

fn click(column: u16, row: u16) -> MouseEvent {
    MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column,
        row,
        modifiers: KeyModifiers::NONE,
    }
}

fn painted_items(rt: &mut TuiRuntime, top: u64) {
    set_item_map(rt, nav_items());
    let panel = rt.surface.panel_state.get_mut("transcript").unwrap();
    panel["leading_rows"] = serde_json::json!(top);
    panel["loading"] = serde_json::json!(false);
    rt.surface.transcript_mouse_area = Some(Rect::new(10, 5, 40, 10));
}

#[tokio::test]
async fn mouse_click_toggles_fold_without_changing_draft_or_input_mode() {
    let (_dir, mut rt, _rx) = make_runtime().await;
    rt.surface.mode = "insert".into();
    rt.surface.input.text = "unfinished draft".into();
    painted_items(&mut rt, 0);
    assert!(rt.handle_mouse(click(12, 7)).await.unwrap());
    assert_eq!(rt.surface.folds.get("b"), Some(&true));
    assert_eq!(rt.surface.transcript_cursor.as_deref(), Some("b"));
    assert_eq!(rt.surface.mode, "insert");
    assert_eq!(rt.surface.input.text, "unfinished draft");
    // A second event before repaint cannot act on stale geometry.
    assert!(!rt.handle_mouse(click(12, 7)).await.unwrap());
    painted_items(&mut rt, 0);
    rt.surface.panel_state.get_mut("transcript").unwrap()["item_map"][1]["open"] =
        serde_json::json!(true);
    assert!(rt.handle_mouse(click(12, 7)).await.unwrap());
    assert_eq!(rt.surface.folds.get("b"), Some(&false));
}

#[tokio::test]
async fn mouse_click_uses_painted_scrolled_rows_not_requested_offset() {
    let (_dir, mut rt, _rx) = make_runtime().await;
    painted_items(&mut rt, 2);
    rt.surface.scroll_offsets.insert("transcript".into(), 65535);
    assert!(rt.handle_mouse(click(10, 5)).await.unwrap());
    assert_eq!(rt.surface.folds.get("b"), Some(&true));
    painted_items(&mut rt, 4);
    assert!(rt.handle_mouse(click(10, 5)).await.unwrap());
    assert_eq!(rt.surface.folds.get("c"), Some(&false));
}

#[tokio::test]
async fn mouse_ignores_blank_nonfoldable_outside_rows_and_modified_clicks() {
    let (_dir, mut rt, _rx) = make_runtime().await;
    painted_items(&mut rt, 0);
    for event in [click(12, 5), click(12, 14), click(9, 7), click(50, 7)] {
        assert!(
            !rt.handle_mouse(event).await.unwrap(),
            "unexpected click: {event:?}"
        );
    }
    let mut modified = click(12, 7);
    modified.modifiers = KeyModifiers::SHIFT;
    assert!(!rt.handle_mouse(modified).await.unwrap());
    modified.modifiers = KeyModifiers::NONE;
    modified.kind = MouseEventKind::Down(MouseButton::Right);
    assert!(!rt.handle_mouse(modified).await.unwrap());
    assert!(rt.surface.folds.is_empty());
    // Clicking expanded output closes it, not just its header.
    assert!(rt.handle_mouse(click(12, 10)).await.unwrap());
    assert_eq!(rt.surface.folds.get("c"), Some(&false));
}

#[tokio::test]
async fn mouse_cannot_click_through_modal_approval_loading_or_autocomplete() {
    let (_dir, mut rt, _rx) = make_runtime().await;
    painted_items(&mut rt, 0);
    rt.surface.modal_stack.push("help".into());
    assert!(!rt.handle_mouse(click(12, 7)).await.unwrap());
    rt.surface.modal_stack.clear();
    rt.snapshot
        .approval
        .batch
        .push(crate::state::ApprovalRequestView {
            approval_id: "pending".into(),
            tool_name: "shell".into(),
            ..Default::default()
        });
    assert!(!rt.handle_mouse(click(12, 7)).await.unwrap());
    rt.snapshot.approval.batch.clear();
    rt.surface.panel_state.get_mut("transcript").unwrap()["loading"] = serde_json::json!(true);
    assert!(!rt.handle_mouse(click(12, 7)).await.unwrap());
    rt.surface.panel_state.get_mut("transcript").unwrap()["loading"] = serde_json::json!(false);
    rt.surface.input.text = "/he".into();
    rt.surface.input.cursor = rt.surface.input.text.len();
    assert!(!rt.compute_autocomplete_items().is_empty());
    assert!(!rt.handle_mouse(click(12, 7)).await.unwrap());
    assert!(rt.surface.folds.is_empty());
}

#[tokio::test]
async fn mouse_resize_reload_and_wheel_invalidate_click_geometry() {
    let (_dir, mut rt, _rx) = make_runtime().await;
    painted_items(&mut rt, 0);
    rt.terminal_resized(30, 12);
    assert!(!rt.handle_mouse(click(12, 7)).await.unwrap());
    painted_items(&mut rt, 0);
    rt.lua_host_replaced();
    assert!(!rt.handle_mouse(click(12, 7)).await.unwrap());
    painted_items(&mut rt, 0);
    let mut wheel = click(12, 7);
    wheel.kind = MouseEventKind::ScrollUp;
    assert!(rt.handle_mouse(wheel).await.unwrap());
    assert_eq!(rt.surface.scroll_offsets["transcript"], 3);
    assert!(!rt.handle_mouse(click(12, 7)).await.unwrap());
    assert!(rt.surface.folds.is_empty());
}

#[tokio::test]
async fn mouse_click_survives_cached_real_frames_and_resize() {
    use rb_ipc::TranscriptMessage;
    use rb_schema::transcript::ContentBlock;
    let (_dir, mut rt, _rx) = make_runtime().await;
    rt.surface.hidden_panels = default_hidden_panels(&rt.lua);
    let mut message = TranscriptMessage::assistant_text("");
    message.content = vec![ContentBlock::ToolUse {
        id: "mouse-shell".into(),
        name: "shell".into(),
        input: serde_json::json!({"command": "printf hello"}),
        preview: None,
    }];
    rt.snapshot.transcript.messages = vec![message];
    for (width, height) in [(80, 24), (80, 24), (60, 16), (100, 30)] {
        let mut terminal = ratatui::Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| rt.draw(frame).unwrap()).unwrap();
        // Narrow layouts can wrap a card beyond the viewport. Scroll its
        // header into view before clicking rather than targeting clipped rows.
        rt.surface.transcript_cursor = Some("mouse-shell".into());
        rt.ensure_cursor_visible();
        terminal.draw(|frame| rt.draw(frame).unwrap()).unwrap();
        let area = rt
            .surface
            .transcript_mouse_area
            .expect("painted transcript");
        let panel = rt.surface.panel_state["transcript"].clone();
        let item = panel["item_map"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["fold_id"] == "mouse-shell")
            .unwrap();
        let top = panel["leading_rows"].as_u64().unwrap();
        let start = item["start_row"].as_u64().unwrap();
        let was_open = item["open"].as_bool().unwrap();
        let row = area.y + u16::try_from(start - top).unwrap();
        assert!(
            rt.handle_mouse(click(area.x, row)).await.unwrap(),
            "click failed at {width}x{height}, area={area:?}, row={row}, panel={panel}"
        );
        assert_eq!(rt.surface.folds.get("mouse-shell"), Some(&!was_open));
    }
}

#[tokio::test]
async fn only_transcript_wheels_consume_queued_ticks_and_keep_the_distance() {
    let (_dir, mut rt, _rx) = make_runtime().await;
    let mut wheel = click(12, 7);
    wheel.kind = MouseEventKind::ScrollUp;
    assert!(
        !rt.handle_mouse_burst(wheel, async { panic!("unclaimed wheel") })
            .await
            .unwrap()
    );
    painted_items(&mut rt, 0);
    assert!(rt.handle_mouse_burst(wheel, async { 3 }).await.unwrap());
    assert_eq!(rt.surface.scroll_offsets["transcript"], 12);
    painted_items(&mut rt, 0);
    wheel.kind = MouseEventKind::ScrollDown;
    assert!(rt.handle_mouse_burst(wheel, async { 1 }).await.unwrap());
    assert_eq!(rt.surface.scroll_offsets["transcript"], 6);
}

#[tokio::test]
async fn mouse_wheel_requires_visible_unobscured_transcript_and_enabled_capture() {
    let (_dir, mut rt, _rx) = make_runtime().await;
    let mut wheel = click(12, 7);
    wheel.kind = MouseEventKind::ScrollUp;
    // Hidden panels and frames with covering floats publish no mouse area.
    assert!(!rt.handle_mouse(wheel).await.unwrap());
    painted_items(&mut rt, 0);
    wheel.column = 60;
    assert!(!rt.handle_mouse(wheel).await.unwrap());
    wheel.column = 12;
    rt.lua.registries.options.lock().unwrap().mouse = false;
    assert!(!rt.handle_mouse(wheel).await.unwrap());
    assert!(!rt.handle_mouse(click(12, 7)).await.unwrap());
    assert!(rt.surface.scroll_offsets.is_empty());
    assert!(rt.surface.folds.is_empty());
}

#[tokio::test]
async fn restart_clicks_use_the_painted_choices_after_resize() {
    let (_dir, mut rt, _rx) = make_runtime().await;
    rt.snapshot.permission.current_mode = Some("dangerous".into());
    // Observe the command result before the client could exec.
    rt.lua
        .eval_json(
            r#"
        local confirm = rb.ui.confirm
        rb.ui.confirm = function(opts, pick)
            picked = "pending"
            return confirm(opts, function(i, ctx)
                local result = pick(i, ctx)
                picked = result and result.action or "cancel"
            end)
        end
        return true
    "#,
        )
        .unwrap();
    for (width, label, expected) in [
        (80, "[Y]", "restart_client.keep"),
        (26, "regular", "restart_client.regular"),
        (36, "Cancel", "cancel"),
    ] {
        rt.execute_command("/restart", "s-1".into()).await.unwrap();
        rt.sync_effects();
        let mut terminal = ratatui::Terminal::new(TestBackend::new(100, 30)).unwrap();
        terminal.draw(|frame| rt.draw(frame).unwrap()).unwrap();
        rt.terminal_resized(width, 20);
        let mut terminal = ratatui::Terminal::new(TestBackend::new(width, 20)).unwrap();
        terminal.draw(|frame| rt.draw(frame).unwrap()).unwrap();
        let rows = screen_rows(&terminal);
        let hit = |needle: &str| {
            rows.iter()
                .enumerate()
                .find_map(|(y, row)| {
                    row.find(needle)
                        .map(|i| click(row[..i].chars().count() as u16, y as u16))
                })
                .unwrap_or_else(|| panic!("missing {needle} in {rows:#?}"))
        };
        let target = hit(label);
        rt.handle_mouse(hit("Restart in")).await.unwrap();
        assert_eq!(rt.lua.eval_json("return picked").unwrap(), "pending");
        rt.lua.registries.options.lock().unwrap().mouse = false;
        assert!(!rt.handle_mouse(target).await.unwrap());
        rt.lua.registries.options.lock().unwrap().mouse = true;
        assert_eq!(rt.lua.eval_json("return picked").unwrap(), "pending");
        assert!(rt.handle_mouse(target).await.unwrap());
        rt.sync_effects();
        assert_eq!(rt.lua.eval_json("return picked").unwrap(), expected);
        assert!(rt.lua_ui.windows.wins.is_empty());
    }
}

// Windows (design R11).

fn ev(kind: MouseEventKind, column: u16, row: u16) -> MouseEvent {
    MouseEvent {
        kind,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    }
}

/// Two overlapping windows at the same corner (`under` is below `over`),
/// each recording its mouse events in a Lua global, `over` with a `scroll`
/// node of 30 rows in a 6-row window.
async fn two_windows() -> (
    tempfile::TempDir,
    TuiRuntime,
    ratatui::Terminal<ratatui::backend::TestBackend>,
) {
    let (dir, mut rt, _rx) = make_runtime().await;
    rt.lua
        .eval_json(
            r#"
            log = {}
            local function rec(name)
                return function(_, e)
                    log[#log + 1] = name .. ":" .. tostring(e.node_id) .. ":" .. e.row .. ":" .. e.col
                        .. ":" .. tostring(e.button or e.dir)
                end
            end
            rb.ui.win.open({ anchor = "NW", row = 2, col = 2, width = 30, height = 10, zindex = 10,
                on_click = rec("under"), on_scroll = rec("under"),
                render = function() return { kind = "text", id = "u", text = "under" } end })
            rb.ui.win.open({ anchor = "NW", row = 4, col = 6, width = 20, height = 6, zindex = 20,
                on_click = rec("over"), on_scroll = rec("over"),
                render = function()
                    local rows = {}
                    for i = 1, 30 do rows[#rows + 1] = { kind = "text", text = "row " .. i } end
                    return { kind = "vstack", children = {
                        { kind = "text", id = "head", text = "head" },
                        { kind = "scroll", id = "body", child = { kind = "vstack", id = "inner", children = rows } },
                    } }
                end })
            return true"#,
        )
        .unwrap();
    rt.pump_ui_effects().await.unwrap();
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24)).unwrap();
    for _ in 0..3 {
        terminal.draw(|f| rt.draw(f).unwrap()).unwrap();
    }
    (dir, rt, terminal)
}

fn win_log(rt: &TuiRuntime) -> serde_json::Value {
    rt.lua.eval_json("return log").unwrap()
}

#[tokio::test]
async fn window_click_hits_the_top_window_and_reports_node_relative_cells() {
    let (_dir, mut rt, _t) = two_windows().await;
    let over = rt
        .lua_ui
        .windows
        .wins
        .values()
        .find(|w| w.spec.zindex == 20)
        .and_then(|w| w.rects)
        .unwrap()
        .inner;
    // Third row of the inner rect: the scroll region starts one row below
    // the header, so the click is in the `inner` node, row 1, col 3.
    let at = (over.x + 3, over.y + 2);
    assert!(rt.handle_mouse(click(at.0, at.1)).await.unwrap());
    let log = win_log(&rt);
    let entry = log[0].as_str().unwrap_or_default();
    assert!(entry.starts_with("over:"), "{log}");
    assert!(entry.ends_with(":1:3:left"), "{log}");
    assert!(entry.starts_with("over:inner:"), "{log}");
    // Over the header: its own id and (0, 1).
    assert!(rt.handle_mouse(click(over.x + 1, over.y)).await.unwrap());
    assert_eq!(win_log(&rt)[1], "over:head:0:1:left");
    // Where only the lower window is.
    let under = rt
        .lua_ui
        .windows
        .wins
        .values()
        .find(|w| w.spec.zindex == 10)
        .and_then(|w| w.rects)
        .unwrap()
        .inner;
    assert!(rt.handle_mouse(click(under.x, under.y)).await.unwrap());
    assert_eq!(win_log(&rt)[2], "under:u:0:0:left");
}

#[tokio::test]
async fn window_wheel_moves_the_scroll_node_and_clamps() {
    let (_dir, mut rt, mut t) = two_windows().await;
    let win = *rt
        .lua_ui
        .windows
        .wins
        .iter()
        .find(|(_, w)| w.spec.zindex == 20)
        .unwrap()
        .0;
    let over = rt.lua_ui.windows.wins[&win].rects.unwrap().inner;
    let (x, y) = (over.x + 2, over.y + 2);
    let state = |rt: &TuiRuntime| {
        rt.lua
            .eval_json(&format!("return rb.ui.win.scroll({win}, 'body')"))
            .unwrap()
    };
    let before = state(&rt);
    assert_eq!(before["offset"], 0, "{before}");
    assert!(before["max"].as_u64().unwrap() > 6, "{before}");
    assert!(
        rt.handle_mouse(ev(MouseEventKind::ScrollDown, x, y))
            .await
            .unwrap()
    );
    assert_eq!(state(&rt)["offset"], 3);
    // The wheel did not reach on_scroll: the scroll node took it.
    assert!(
        win_log(&rt).as_array().is_none_or(|l| l.is_empty())
            && win_log(&rt).as_object().is_none_or(|o| o.is_empty())
    );
    for _ in 0..40 {
        rt.handle_mouse(ev(MouseEventKind::ScrollDown, x, y))
            .await
            .unwrap();
    }
    let max = before["max"].clone();
    assert_eq!(state(&rt)["offset"], max);
    for _ in 0..40 {
        rt.handle_mouse(ev(MouseEventKind::ScrollUp, x, y))
            .await
            .unwrap();
    }
    assert_eq!(state(&rt)["offset"], 0);
    // Lua sets it, clamped.
    rt.lua
        .eval_json(&format!("rb.ui.win.scroll({win}, 'body', 500) return true"))
        .unwrap();
    assert_eq!(state(&rt)["offset"], max);
    t.draw(|f| rt.draw(f).unwrap()).unwrap();
    // Over the header there is no scroll node: on_scroll hears the wheel.
    rt.handle_mouse(ev(MouseEventKind::ScrollDown, over.x + 1, over.y))
        .await
        .unwrap();
    assert_eq!(win_log(&rt)[0], "over:head:0:1:down");
}

#[tokio::test]
async fn window_mouse_yields_to_approvals_and_needs_mouse_enabled() {
    let (_dir, mut rt, _t) = two_windows().await;
    let over = rt
        .lua_ui
        .windows
        .wins
        .values()
        .find(|w| w.spec.zindex == 20)
        .and_then(|w| w.rects)
        .unwrap()
        .inner;
    rt.snapshot
        .approval
        .batch
        .push(crate::state::ApprovalRequestView {
            approval_id: "pending".into(),
            tool_name: "shell".into(),
            ..Default::default()
        });
    assert!(!rt.handle_mouse(click(over.x, over.y)).await.unwrap());
    assert!(
        win_log(&rt).as_array().is_none_or(|l| l.is_empty())
            && win_log(&rt).as_object().is_none_or(|o| o.is_empty())
    );
    rt.snapshot.approval.batch.clear();
    rt.lua.registries.options.lock().unwrap().mouse = false;
    assert!(!rt.handle_mouse(click(over.x, over.y)).await.unwrap());
    assert!(
        !rt.handle_mouse(ev(MouseEventKind::ScrollDown, over.x, over.y))
            .await
            .unwrap()
    );
    assert!(
        win_log(&rt).as_array().is_none_or(|l| l.is_empty())
            && win_log(&rt).as_object().is_none_or(|o| o.is_empty())
    );
}

fn hit_text(terminal: &ratatui::Terminal<TestBackend>, label: &str) -> MouseEvent {
    screen_rows(terminal)
        .iter()
        .enumerate()
        .find_map(|(i, row)| {
            let (prefix, _) = row.split_once(label)?;
            Some(click(crate::text::width(prefix) as u16, i as u16))
        })
        .unwrap_or_else(|| panic!("missing {label}: {:?}", screen_rows(terminal)))
}

fn capture_clipboard(rt: &mut TuiRuntime) -> std::sync::Arc<std::sync::Mutex<Vec<String>>> {
    let copied = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = copied.clone();
    *rt.lua.registries.clipboard.lock().unwrap() =
        crate::lua::ClipboardCopy(std::sync::Arc::new(move |text: &str| {
            seen.lock().unwrap().push(text.to_string());
            true
        }));
    copied
}

#[tokio::test]
async fn transcript_drag_highlights_and_copies_once_on_release() {
    let (_dir, mut rt, _rx) = make_runtime().await;
    let copied = capture_clipboard(&mut rt);
    rt.snapshot.transcript.messages = vec![rb_ipc::TranscriptMessage::assistant_text(
        "Select the gateway here.",
    )];
    let mut terminal = ratatui::Terminal::new(TestBackend::new(120, 36)).unwrap();
    terminal.draw(|f| rt.draw(f).unwrap()).unwrap();
    let start = hit_text(&terminal, "gateway");
    let mut end = click(start.column + 6, start.row);
    rt.handle_mouse(start).await.unwrap();
    end.kind = MouseEventKind::Drag(MouseButton::Left);
    assert!(rt.handle_mouse(end).await.unwrap());
    terminal.draw(|f| rt.draw(f).unwrap()).unwrap();
    assert!(
        terminal.backend().buffer()[(start.column, start.row)]
            .modifier
            .contains(ratatui::style::Modifier::REVERSED)
    );
    assert!(copied.lock().unwrap().is_empty());
    end.kind = MouseEventKind::Up(MouseButton::Left);
    rt.handle_mouse(end).await.unwrap();
    for _ in 0..2 {
        terminal.draw(|f| rt.draw(f).unwrap()).unwrap();
    }
    assert_eq!(*copied.lock().unwrap(), ["gateway"]);
    rt.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
        .await
        .unwrap();
    assert!(rt.surface.transcript_selection.is_none());
}

#[tokio::test]
async fn inline_actions_pick_the_clicked_scene_and_export_only_after_save() {
    let (_dir, mut rt, log) = make_runtime_logging().await;
    rt.snapshot.session_id = Some("diagrams".into());
    let copied = capture_clipboard(&mut rt);
    rt.snapshot.transcript.messages = vec![rb_ipc::TranscriptMessage::assistant_text(
        "First\n\n```excalidraw\n{\"first\":true}\n```\n\nSecond\n\n```excalidraw\n{\"second\":true}\n```",
    )];
    let mut terminal = ratatui::Terminal::new(TestBackend::new(120, 36)).unwrap();
    terminal.draw(|f| rt.draw(f).unwrap()).unwrap();
    let export = hit_text(&terminal, "[ Export ]");
    assert_eq!(
        export.column + "[ Export ]".len() as u16,
        terminal.backend().buffer().area.right() - 1,
        "align actions to the transcript margin"
    );
    assert!(
        rt.handle_mouse(hit_text(&terminal, "Export ]"))
            .await
            .unwrap()
    );
    rt.handle_paste("drawing.svg").await.unwrap();
    terminal.draw(|f| rt.draw(f).unwrap()).unwrap();
    assert!(
        sent(&log)
            .await
            .iter()
            .all(|r| !matches!(r, ClientRequest::ExportDiagram { .. }))
    );
    rt.handle_mouse(hit_text(&terminal, "Save · Enter"))
        .await
        .unwrap();
    assert!(sent(&log).await.iter().any(
        |r| matches!(r, ClientRequest::ExportDiagram{index:0,path,..} if path=="drawing.svg")
    ));
    assert!(rt.surface.input.text.is_empty());
    rt.open_diagrams();
    terminal.draw(|f| rt.draw(f).unwrap()).unwrap();
    hit_text(&terminal, "2 / 2");
    rt.handle_mouse(hit_text(&terminal, "01  Excalidraw"))
        .await
        .unwrap();
    terminal.draw(|f| rt.draw(f).unwrap()).unwrap();
    hit_text(&terminal, "1 / 2");
    rt.handle_mouse(hit_text(&terminal, "[ Copy source ]"))
        .await
        .unwrap();
    assert_eq!(*copied.lock().unwrap(), [r#"{"first":true}"#]);
    let mut wheel = click(6, 3);
    wheel.kind = MouseEventKind::ScrollDown;
    rt.handle_mouse(wheel).await.unwrap();
    terminal.draw(|f| rt.draw(f).unwrap()).unwrap();
    hit_text(&terminal, "2 / 2");
}
