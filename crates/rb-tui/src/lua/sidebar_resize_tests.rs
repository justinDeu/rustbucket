//! Sidebar-width reflow under the ordinary callback budget; no wall-clock timing.
use super::*;
use serde_json::{Value as Json, json};

type Frame = (String, Json);

fn host() -> UiLuaHost {
    let host = UiLuaHost::new().unwrap();
    host.load_stdlib().unwrap();
    host.lua
        .load("clock = 0; clock_step = 0; rb.ui.monotonic_ms = function() clock = clock + clock_step; return clock end")
        .exec()
        .unwrap();
    host
}

fn sliced(host: &UiLuaHost) {
    // Leave enough simulated time to reflow a viewport, but not all 21
    // messages. Runtime tests also exercise the one-message-per-slice clock.
    host.lua.globals().set("clock_step", 2).unwrap();
}

fn context() -> Json {
    let mut messages: Vec<Json> = (0..18).map(|i| json!({
        "id": format!("message-{i}"), "role": "Assistant",
        "content": [{"type": "text", "text": format!("Message {i}: **carefully styled** words wrap differently when the sidebar opens. Alpha bravo charlie delta echo foxtrot golf hotel india juliet kilo lima.")}]
    })).collect();
    messages.push(json!({"id": "tool", "role": "Assistant", "content": [
        {"type": "tool_use", "id": "read", "name": "read_file", "input": {"path": "example.txt"}}
    ]}));
    messages.push(json!({"id": "result", "role": "User", "content": [
        {"type": "tool_result", "tool_use_id": "read", "output": "FOLD_CONTENT alpha bravo charlie delta echo foxtrot golf hotel india juliet kilo lima"}
    ]}));
    messages.push(json!({"id": "tail", "role": "Assistant", "content": [
        {"type": "text", "text": "LATEST_TAIL **styled** alpha bravo charlie delta echo foxtrot golf hotel india juliet kilo lima november oscar papa quebec romeo sierra tango."}
    ]}));
    json!({"panel_id": "transcript", "area": {"width": 80, "height": 18},
        "scroll_offset": 0, "mode": "normal", "folds": {"read": false},
        "state": {"transcript": {"messages": messages,
            "streaming": {"text": "", "thinking": "", "tool_uses": [], "waiting": false}}}})
}

fn render(host: &UiLuaHost, ctx: &Json) -> Frame {
    let renderer = host
        .registries
        .panels
        .lock()
        .unwrap()
        .get("transcript")
        .unwrap()
        .renderer_id
        .clone()
        .unwrap();
    let node = host
        .call_panel_render(&renderer, ctx.clone())
        .expect("ordinary render budget");
    let panel = host
        .lua
        .load("return rb.ui.state.get_panel('transcript')")
        .eval::<Value>()
        .unwrap();
    (format!("{node:?}"), lua_value_to_json_serde(panel).unwrap())
}

fn finish(host: &UiLuaHost, ctx: &Json) -> Frame {
    for _ in 0..100 {
        let frame = render(host, ctx);
        if frame.1["loading"] == false {
            return frame;
        }
    }
    panic!("exact index never completed");
}

fn exact(actual: &Frame, reference: &Frame) {
    assert_eq!(actual.0, reference.0, "visible rows and styles");
    assert_eq!(actual.1["total_rows"], reference.1["total_rows"]);
    assert_eq!(
        actual.1["item_map"], reference.1["item_map"],
        "full navigation map must be republished after switching widths"
    );
    assert_ne!(actual.1["item_map_unchanged"], true);
    assert_eq!(actual.1["loading"], false);
}

fn preview(actual: &Frame, reference: &Frame, old: &Frame) {
    assert_eq!(
        actual.1["loading"], true,
        "exact indexing must still be sliced"
    );
    assert!(!actual.0.contains("Loading conversation"));
    assert_ne!(actual.0, old.0, "must not reuse an old-width node");
    assert_eq!(
        actual.0, reference.0,
        "first resize must already reflow the visible neighborhood"
    );
}

#[test]
fn sidebar_resize_first_frame_reflows_live_tail_then_republishes_cached_maps() {
    let host = host();
    let mut ctx = context();
    let wide = finish(&host, &ctx);
    sliced(&host);
    ctx["area"]["width"] = json!(38);
    ctx["state"]["transcript"]["streaming"]["text"] =
        json!("LIVE_STREAM alpha bravo charlie delta echo");
    ctx["state"]["transcript"]["queued_messages"] = json!([
        {"index": 0, "text": "QUEUED_INPUT alpha bravo charlie", "hidden_lines": 0}
    ]);
    let narrow_reference = render(&self::host(), &ctx);
    let first = render(&host, &ctx);
    preview(&first, &narrow_reference, &wide);
    assert!(first.0.contains("LIVE_STREAM"));
    assert!(first.0.contains("QUEUED_INPUT"));
    // The live tail is not frozen in the provisional or completed width cache.
    ctx["state"]["transcript"]["streaming"]["text"] =
        json!("LIVE_UPDATED alpha bravo charlie delta echo");
    let narrow_reference = render(&self::host(), &ctx);
    let next = render(&host, &ctx);
    assert_eq!(next.0, narrow_reference.0);
    exact(&finish(&host, &ctx), &narrow_reference);
    for width in [80, 38, 80, 38] {
        ctx["area"]["width"] = json!(width);
        exact(&render(&host, &ctx), &render(&self::host(), &ctx));
    }
}

#[test]
fn sidebar_resize_scrolled_message_and_intra_row_anchor_survive_completion() {
    let host = host();
    let mut ctx = context();
    let wide = finish(&host, &ctx);
    let item = &wide.1["item_map"][6];
    let intra = 1;
    let top = item["start_row"].as_u64().unwrap() + intra;
    ctx["scroll_offset"] = json!(wide.1["total_rows"].as_u64().unwrap() - 18 - top);
    let old = render(&host, &ctx);
    sliced(&host);
    ctx["area"]["width"] = json!(38);
    let reference_host = self::host();
    let mut reference_ctx = ctx.clone();
    reference_ctx["scroll_offset"] = json!(0);
    let narrow = render(&reference_host, &reference_ctx);
    let target = narrow.1["item_map"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["item_id"] == item["item_id"])
        .unwrap();
    let new_top = target["start_row"].as_u64().unwrap() + intra;
    reference_ctx["scroll_offset"] = json!(narrow.1["total_rows"].as_u64().unwrap() - 18 - new_top);
    let expected = render(&reference_host, &reference_ctx);
    let first = render(&host, &ctx);
    preview(&first, &expected, &old);
    let complete = finish(&host, &ctx);
    assert_eq!(
        complete.0, first.0,
        "completion must not jump from the provisional anchor"
    );
    assert_eq!(
        complete.1["scroll"]["offset"],
        reference_ctx["scroll_offset"]
    );
    assert_eq!(complete.1["item_map"], narrow.1["item_map"]);
    assert_eq!(complete.1["total_rows"], narrow.1["total_rows"]);
}

#[test]
fn sidebar_resize_pending_scroll_requests_move_preview_and_survive_completion() {
    for (start, delta) in [(40, 18), (40, 3), (0, 18), (40, 0), (40, 65535)] {
        let host = host();
        let mut ctx = context();
        finish(&host, &ctx);
        ctx["scroll_offset"] = json!(start);
        render(&host, &ctx);
        // An exact resize establishes the logical anchor independently of the
        // provisional path; then apply the same runtime Page/wheel command.
        let reference_host = self::host();
        let mut reference_ctx = context();
        finish(&reference_host, &reference_ctx);
        reference_ctx["scroll_offset"] = json!(start);
        render(&reference_host, &reference_ctx);
        reference_ctx["area"]["width"] = json!(38);
        let anchored = render(&reference_host, &reference_ctx);
        let requested = if delta == 0 || delta == 65535 {
            delta
        } else {
            start + delta
        };
        reference_ctx["scroll_offset"] = if delta == 0 || delta == 65535 {
            json!(delta)
        } else {
            json!(anchored.1["scroll"]["offset"].as_u64().unwrap() + delta)
        };
        let expected = render(&reference_host, &reference_ctx);
        sliced(&host);
        ctx["area"]["width"] = json!(38);
        let first = render(&host, &ctx);
        assert_eq!(first.1["loading"], true);
        ctx["scroll_offset"] = json!(requested);
        let moved = render(&host, &ctx);
        assert_eq!(moved.1["loading"], true);
        assert_eq!(moved.0, expected.0, "start={start}, command={delta}");
        let completed = finish(&host, &ctx);
        assert_eq!(
            completed.0, expected.0,
            "completion start={start}, command={delta}"
        );
        assert_eq!(
            completed.1["scroll"]["offset"],
            expected.1["scroll"]["offset"]
        );
    }
}

#[test]
fn sidebar_resize_rapid_toggle_preserves_scrolled_preview_anchor() {
    for (start, preview_delta, toggle_delta) in [(40, 18, 0), (40, 3, 2), (0, 18, 0), (0, 0, 3)] {
        let host = host();
        let reference_host = self::host();
        let mut ctx = context();
        let mut reference_ctx = context();
        for (h, c) in [(&host, &mut ctx), (&reference_host, &mut reference_ctx)] {
            finish(h, c);
            c["scroll_offset"] = json!(start);
            render(h, c);
            c["area"]["width"] = json!(38);
        }
        let anchored = render(&reference_host, &reference_ctx);
        sliced(&host);
        assert_eq!(render(&host, &ctx).1["loading"], true);
        ctx["scroll_offset"] = json!(start + preview_delta);
        reference_ctx["scroll_offset"] =
            json!(anchored.1["scroll"]["offset"].as_u64().unwrap() + preview_delta);
        let expected_preview = render(&reference_host, &reference_ctx);
        let moved = render(&host, &ctx);
        assert_eq!(moved.1["loading"], true);
        assert_eq!(moved.0, expected_preview.0);

        // Return before indexing completes, optionally with another wheel
        // delta not yet rendered. The exact path independently establishes
        // the narrow logical top, then anchors it at the restored width.
        ctx["area"]["width"] = json!(80);
        ctx["scroll_offset"] = json!(start + preview_delta + toggle_delta);
        reference_ctx["area"]["width"] = json!(80);
        reference_ctx["scroll_offset"] =
            json!(expected_preview.1["scroll"]["offset"].as_u64().unwrap() + toggle_delta);
        let expected = render(&reference_host, &reference_ctx);
        let restored = render(&host, &ctx);
        exact(&restored, &expected);
        assert_eq!(
            restored.1["scroll"]["offset"],
            expected.1["scroll"]["offset"]
        );
    }
}

#[test]
fn sidebar_resize_pending_bottom_scroll_with_fresh_tail_matches_exact_path() {
    for tail in ["streaming", "queued", "both"] {
        for path in ["complete", "toggle_after_scroll", "toggle_with_scroll"] {
            let host = host();
            let reference_host = self::host();
            let mut ctx = context();
            if tail != "queued" {
                ctx["state"]["transcript"]["streaming"]["text"] =
                    json!("LIVE_STREAM alpha bravo charlie delta echo");
            }
            if tail != "streaming" {
                ctx["state"]["transcript"]["queued_messages"] = json!([
                    {"index": 0, "text": "QUEUED_INPUT alpha bravo charlie", "hidden_lines": 0}
                ]);
            }
            let mut reference_ctx = ctx.clone();
            finish(&host, &ctx);
            finish(&reference_host, &reference_ctx);
            ctx["area"]["width"] = json!(38);
            reference_ctx["area"]["width"] = json!(38);
            sliced(&host);
            let first = render(&host, &ctx);
            let bottom = render(&reference_host, &reference_ctx);
            assert_eq!(first.1["loading"], true);
            assert_eq!(first.0, bottom.0, "{tail}: bottom preview");

            // Both paths leave the same displayed bottom. Only the reference
            // has an exact narrow index when the upward wheel delta arrives.
            ctx["scroll_offset"] = json!(3);
            reference_ctx["scroll_offset"] = json!(3);
            if path == "toggle_with_scroll" {
                ctx["area"]["width"] = json!(80);
                reference_ctx["area"]["width"] = json!(80);
            }
            let moved = render(&host, &ctx);
            let expected = render(&reference_host, &reference_ctx);
            assert_eq!(moved.0, expected.0, "{tail}: {path}");
            if path == "toggle_with_scroll" {
                exact(&moved, &expected);
            } else {
                assert_eq!(moved.1["loading"], true);
                if path == "complete" {
                    let completed = finish(&host, &ctx);
                    assert_eq!(completed.0, expected.0, "{tail}: completion");
                    assert_eq!(
                        completed.1["scroll"]["offset"],
                        expected.1["scroll"]["offset"]
                    );
                    assert_eq!(completed.1["item_map"], bottom.1["item_map"]);
                } else {
                    ctx["area"]["width"] = json!(80);
                    reference_ctx["area"]["width"] = json!(80);
                    reference_ctx["scroll_offset"] = expected.1["scroll"]["offset"].clone();
                    exact(
                        &render(&host, &ctx),
                        &render(&reference_host, &reference_ctx),
                    );
                }
            }
        }
    }
}

#[test]
fn sidebar_resize_far_pending_scroll_through_empty_records_still_completes() {
    let host = host();
    let mut ctx = context();
    let messages = ctx["state"]["transcript"]["messages"]
        .as_array_mut()
        .unwrap();
    for i in 0..200 {
        messages.insert(
            10,
            json!({"id": format!("empty-{i}"), "role": "Assistant",
            "content": [{"type": "text", "text": ""}]}),
        );
    }
    finish(&host, &ctx);
    ctx["scroll_offset"] = json!(10);
    render(&host, &ctx);
    sliced(&host);
    ctx["area"]["width"] = json!(38);
    assert_eq!(render(&host, &ctx).1["loading"], true);
    ctx["scroll_offset"] = json!(60000);
    let mut loaded = 0;
    let mut complete = None;
    for _ in 0..300 {
        let frame = render(&host, &ctx);
        if frame.1["loading"] == false {
            complete = Some(frame);
            break;
        }
        let next = frame.1["loaded_messages"].as_u64().unwrap();
        assert!(
            next > loaded,
            "foreground traversal must not starve indexing"
        );
        loaded = next;
    }
    ctx["scroll_offset"] = json!(65535);
    let reference = render(&self::host(), &ctx);
    assert_eq!(
        complete.expect("bounded traversal must complete").0,
        reference.0
    );
}

#[test]
fn sidebar_resize_preview_preserves_search_and_cursor_decorations() {
    for cursor in ["tail", "read", "message-17"] {
        let host = host();
        let mut ctx = context();
        ctx["transcript_cursor"] = json!(cursor);
        ctx["search"] = json!({"query": "alpha", "matches": [17, 18, 20],
            "current_message": 20});
        let wide = finish(&host, &ctx);
        sliced(&host);
        ctx["area"]["width"] = json!(38);
        let reference = render(&self::host(), &ctx);
        let first = render(&host, &ctx);
        preview(&first, &reference, &wide);
        assert_eq!(first.1["item_map"], json!({}));
        assert!(first.0.contains("search.match.active"));
        assert!(first.0.contains("search.match"));
        assert!(first.0.contains("ui.transcript.gutter.cursor"), "{cursor}");
        exact(&finish(&host, &ctx), &reference);
    }
}

#[test]
fn sidebar_resize_pending_width_resumes_and_third_width_evicts_oldest() {
    let host = host();
    let mut ctx = context();
    let wide = finish(&host, &ctx);
    sliced(&host);
    ctx["area"]["width"] = json!(38);
    let pending = render(&host, &ctx);
    assert_eq!(pending.1["loading"], true);
    ctx["area"]["width"] = json!(80);
    exact(&render(&host, &ctx), &wide);
    ctx["area"]["width"] = json!(38);
    let resumed = render(&host, &ctx);
    assert!(
        resumed.1["loaded_messages"].as_u64().unwrap()
            > pending.1["loaded_messages"].as_u64().unwrap(),
        "pending work must resume, not restart"
    );
    exact(&finish(&host, &ctx), &render(&self::host(), &ctx));
    ctx["area"]["width"] = json!(52);
    assert_eq!(render(&host, &ctx).1["loading"], true);
    exact(&finish(&host, &ctx), &render(&self::host(), &ctx));
    ctx["area"]["width"] = json!(38);
    exact(&render(&host, &ctx), &render(&self::host(), &ctx));
    ctx["area"]["width"] = json!(80);
    let evicted = render(&host, &ctx);
    preview(
        &evicted,
        &wide,
        &render(&self::host(), &{
            let mut narrow = ctx.clone();
            narrow["area"]["width"] = json!(38);
            narrow
        }),
    );
    exact(&finish(&host, &ctx), &wide);
}

#[test]
fn sidebar_resize_mutations_never_restore_stale_width_frames() {
    for mutation in ["theme", "fold", "append", "rewind"] {
        let host = host();
        let mut ctx = context();
        finish(&host, &ctx);
        ctx["area"]["width"] = json!(38);
        finish(&host, &ctx);
        sliced(&host);
        let reference_host = self::host();
        match mutation {
            "theme" => for h in [&host, &reference_host] {
                h.lua.load("rb.ui.theme.set_theme('one-light')").exec().unwrap();
            },
            "fold" => ctx["folds"]["read"] = json!(true),
            "append" => ctx["state"]["transcript"]["messages"].as_array_mut().unwrap().push(json!({
                "id": "appended", "role": "User", "content": [{"type": "text", "text": "APPENDED_NEW_CONTENT after both widths were cached"}]
            })),
            "rewind" => ctx["state"]["transcript"]["messages"].as_array_mut().unwrap().truncate(12),
            _ => unreachable!(),
        }
        exact(&finish(&host, &ctx), &render(&reference_host, &ctx));
        ctx["area"]["width"] = json!(80);
        let reference_host = self::host();
        if mutation == "theme" {
            reference_host
                .lua
                .load("rb.ui.theme.set_theme('one-light')")
                .exec()
                .unwrap();
        }
        let reference = render(&reference_host, &ctx);
        let first = render(&host, &ctx);
        assert!(!first.0.contains("Loading conversation"), "{mutation}");
        assert_eq!(first.0, reference.0, "{mutation}: stale cached frame");
        let complete = if first.1["loading"] == false {
            first
        } else {
            finish(&host, &ctx)
        };
        exact(&complete, &reference);
    }
}
