//! Presentation changes must invalidate every width and cooperative index.
use super::*;
use serde_json::{Value as Json, json};

fn host() -> UiLuaHost {
    let host = UiLuaHost::new().unwrap();
    host.load_stdlib().unwrap();
    host.lua
        .load(include_str!(
            "../../../../runtime/ui/tests/transcript_generation.lua"
        ))
        .exec()
        .unwrap();
    host
}

fn context(count: usize) -> Json {
    let messages: Vec<_> = (0..count)
        .map(|i| {
            json!({"id": format!("m{i}"), "role": "Assistant", "content": [
                {"type": "tool_use", "id": format!("call{i}"), "name": "custom", "input": {}}
            ]})
        })
        .collect();
    json!({"panel_id": "transcript", "area": {"width": 80, "height": 12},
        "scroll_offset": 0, "state": {"transcript": {"messages": messages}}})
}

fn render(host: &UiLuaHost, ctx: &Json) -> (String, Json) {
    let id = host
        .registries
        .panels
        .lock()
        .unwrap()
        .get("transcript")
        .unwrap()
        .renderer_id
        .clone()
        .unwrap();
    let node = host.call_panel_render(&id, ctx.clone()).unwrap();
    let panel = host
        .lua
        .load("return rb.ui.state.get_panel('transcript')")
        .eval::<Value>()
        .unwrap();
    (format!("{node:?}"), lua_value_to_json_serde(panel).unwrap())
}

fn finish(host: &UiLuaHost, ctx: &mut Json) -> (String, Json) {
    let mut previous = (0, 0);
    for _ in 0..1000 {
        let frame = render(host, ctx);
        if frame.1["loading"] != true {
            ctx["scroll_offset"] = frame.1["scroll"]["offset"].clone();
            return frame;
        }
        let loaded = (
            frame.1["correlation_progress"].as_u64().unwrap(),
            frame.1["loaded_messages"].as_u64().unwrap(),
        );
        assert!(loaded > previous, "background indexing must never starve");
        previous = loaded;
        assert_eq!(frame.1["total_rows"], 0);
        assert_ne!(frame.1["item_map_unchanged"], true);
        let map = &frame.1["item_map"];
        assert!(
            map.as_array().is_some_and(Vec::is_empty)
                || map.as_object().is_some_and(serde_json::Map::is_empty)
        );
        assert!(!frame.0.contains("OLD:"), "no stale preview rows");
    }
    panic!("index failed to complete")
}

#[test]
fn transcript_role_format_reflows_cached_widths_and_pending() {
    let host = host();
    let mut ctx = context(60);
    for (i, message) in ctx["state"]["transcript"]["messages"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .enumerate()
    {
        message["role"] = json!(if i % 2 == 0 { "User" } else { "Assistant" });
        message["content"] =
            json!([{"type": "text", "text": "hello 世界 words wrapping across lines"}]);
    }
    for width in [80, 43] {
        ctx["area"]["width"] = json!(width);
        let frame = render(&host, &ctx);
        assert!(frame.0.contains("❯ "));
        assert!(frame.0.contains("● "));
    }
    host.lua.load("generation_test.step = 25").exec().unwrap();
    ctx["area"]["width"] = json!(61);
    assert_eq!(render(&host, &ctx).1["loading"], true);
    host.lua
        .load(
            r#"
        rb.opt.ui.transcript = {
            roles = {
                user = { prefix = '界 ', continuation = '│ ', padding_top = 1, padding_bottom = 2 },
                assistant = { prefix = '', continuation = '', padding_top = 1 },
            },
            gutter = { cursor = '┃' },
        }
    "#,
        )
        .exec()
        .unwrap();
    for width in [61, 43, 80, 5] {
        ctx["area"]["width"] = json!(width);
        let frame = finish(&host, &mut ctx);
        assert!(!frame.0.contains("❯ "));
        assert!(!frame.0.contains("● "));
        assert_eq!(render(&host, &ctx).0, frame.0);
    }
    // The continuation prefixes the wrapped rows of one long user message,
    // where the whole message is the visible window.
    ctx["state"]["transcript"]["messages"] = json!([{
        "id": "u", "role": "User",
        "content": [{"type": "text", "text":
            "one two three four five six seven eight nine ten eleven twelve"}]
    }]);
    ctx["area"]["width"] = json!(30);
    let frame = finish(&host, &mut ctx);
    assert!(
        frame.0.contains("界 "),
        "the user prefix shows: {}",
        frame.0
    );
    assert!(
        frame.0.contains("│ "),
        "the user continuation shows: {}",
        frame.0
    );
    assert_eq!(render(&host, &ctx).0, frame.0);
    // The gutter's cursor glyph is an option too: with the cursor on this
    // message, its bar carries the configured glyph.
    ctx["mode"] = json!("normal");
    ctx["transcript_cursor"] = json!("u");
    let frame = finish(&host, &mut ctx);
    assert!(
        frame.0.contains("┃"),
        "the configured cursor glyph shows: {}",
        frame.0
    );
}

#[test]
fn transcript_role_options_validate_through_the_schema_and_empty_text_is_stable() {
    let host = host();
    let mut ctx = context(1);
    ctx["state"]["transcript"]["messages"] = json!([
        {"id":"user", "role":"User", "content":[{"type":"text", "text":"hello"}]},
        {"id":"assistant", "role":"Assistant", "content":[{"type":"text", "text":""}]}
    ]);
    let old = render(&host, &ctx);
    // What `configure` used to check, the option schema now does: a padding
    // out of range or of the wrong type is refused at the assignment, and
    // the frame that stood before it is unchanged.
    for invalid in [
        "rb.opt.ui.transcript = { roles = { user = { padding_top = -1 } } }",
        "rb.opt.ui.transcript = { roles = { user = { padding_bottom = 17 } } }",
        "rb.opt.ui.transcript = { roles = { user = { padding_top = 0.5 } } }",
        "rb.opt.ui.transcript = { roles = { user = { prefix = 5 } } }",
    ] {
        assert!(
            host.lua.load(invalid).exec().is_err(),
            "the schema refuses {invalid}"
        );
        assert_eq!(render(&host, &ctx).0, old.0);
    }
    // The removed panel call names what replaced it.
    assert!(
        host.lua
            .load("require('rb.ui.panels.transcript').configure({ user = {} })")
            .exec()
            .is_err()
    );
    host.lua
        .load("rb.opt.ui.transcript = { roles = { user = { prefix = '│ ', continuation = '│ ', padding_top = 1, padding_bottom = 1 } } }")
        .exec()
        .unwrap();
    let frame = finish(&host, &mut ctx);
    assert_eq!(
        frame.1["total_rows"].as_u64().unwrap(),
        old.1["total_rows"].as_u64().unwrap() + 2
    );
    assert!(frame.0.contains("│ "));
    assert_eq!(render(&host, &ctx).0, frame.0);
}

#[test]
fn transcript_role_format_preserves_scrolled_message_anchor() {
    let host = host();
    let mut ctx = context(200);
    for (i, message) in ctx["state"]["transcript"]["messages"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .enumerate()
    {
        message["role"] = json!("User");
        message["content"] = json!([{"type":"text", "text":format!("ANCHOR:{i}: hello")}]);
    }
    ctx["scroll_offset"] = json!(100);
    let old = render(&host, &ctx);
    ctx["scroll_offset"] = old.1["scroll"]["offset"].clone();
    let anchor = old
        .0
        .split("ANCHOR:")
        .nth(1)
        .unwrap()
        .split(':')
        .next()
        .unwrap();
    host.lua
        .load("generation_test.step = 25; rb.opt.ui.transcript = { roles = { user = { prefix = '│ ', continuation = '│ ', padding_bottom = 2 } } }")
        .exec()
        .unwrap();
    let new = finish(&host, &mut ctx);
    assert_eq!(
        new.0
            .split("ANCHOR:")
            .nth(1)
            .unwrap()
            .split(':')
            .next()
            .unwrap(),
        anchor
    );
    assert_eq!(render(&host, &ctx).0, new.0);
}

#[test]
fn transcript_generation_replacement_invalidates_both_widths_and_pending() {
    for replacement in ["tool", "native", "invalidate"] {
        let host = host();
        let mut ctx = context(60);
        assert!(render(&host, &ctx).0.contains("OLD:"));
        ctx["area"]["width"] = json!(43);
        assert!(render(&host, &ctx).0.contains("OLD:"));
        host.lua.load("generation_test.step = 25").exec().unwrap();
        ctx["area"]["width"] = json!(61);
        assert_eq!(render(&host, &ctx).1["loading"], true);
        host.lua.load(format!("generation_test.label = 'NEW'; generation_test.lines = 3; generation_test.{replacement}()"))
            .exec().unwrap();
        for width in [61, 43, 80] {
            ctx["area"]["width"] = json!(width);
            let frame = finish(&host, &mut ctx);
            assert!(frame.0.contains("NEW:"));
            assert!(!frame.0.contains("OLD:"));
            assert!(!frame.1["item_map"].as_array().unwrap().is_empty());
            let warm = render(&host, &ctx);
            assert_eq!(warm.1["item_map_unchanged"], true);
            assert_eq!(warm.0, frame.0);
        }
    }
}

#[test]
fn transcript_generation_replaces_warm_rows_at_the_same_width() {
    for replacement in ["tool", "native", "invalidate"] {
        let host = host();
        let mut ctx = context(10);
        assert!(render(&host, &ctx).0.contains("OLD:"));
        assert_eq!(render(&host, &ctx).1["item_map_unchanged"], true);
        host.lua.load(format!("generation_test.label = 'NEW'; generation_test.lines = 3; generation_test.{replacement}()"))
            .exec().unwrap();
        let frame = finish(&host, &mut ctx);
        assert!(frame.0.contains("NEW:"));
        assert!(!frame.0.contains("OLD:"));
        assert_ne!(frame.1["item_map_unchanged"], true);
    }
}

#[test]
fn transcript_generation_keeps_logical_anchor_during_cooperative_reflow() {
    let host = host();
    let mut ctx = context(200);
    ctx["scroll_offset"] = json!(100);
    let old = render(&host, &ctx);
    ctx["scroll_offset"] = old.1["scroll"]["offset"].clone();
    let first = old.0.find("OLD:call").unwrap();
    let anchor = old.0[first + 4..].split(':').next().unwrap();
    host.lua.load("generation_test.label = 'NEW'; generation_test.lines = 4; generation_test.step = 25; generation_test.invalidate()")
        .exec().unwrap();
    let new = finish(&host, &mut ctx);
    let first = new.0.find("NEW:call").unwrap();
    assert_eq!(new.0[first + 4..].split(':').next().unwrap(), anchor);
    assert!(new.1["total_rows"].as_u64().unwrap() > old.1["total_rows"].as_u64().unwrap());
}

#[test]
fn transcript_correlation_is_cooperative_and_published_before_rendering() {
    let host = host();
    host.lua
        .load(
            r#"
        generation_test.step = 25
        generation_test.label = 'NEW'
        rb.ui.hook.set('tool.call', function(vm, ctx)
            assert(vm.result and vm.result.text == 'answer:' .. vm.id,
                'renderer observed incomplete correlation')
            return generation_test.card(vm)
        end, { key = 'custom' })
    "#,
        )
        .exec()
        .unwrap();
    let mut ctx = context(30);
    for i in 0..30 {
        ctx["state"]["transcript"]["messages"]
            .as_array_mut()
            .unwrap()
            .push(json!({
                "id": format!("r{i}"), "role": "User", "content": [
                    {"type": "tool_result", "tool_use_id": format!("call{i}"),
                     "output": format!("answer:call{i}"), "is_error": false}
                ]
            }));
    }
    let first = render(&host, &ctx);
    assert_eq!(first.1["loading"], true);
    assert_eq!(first.1["correlation_progress"], 1);
    assert_eq!(first.1["loaded_messages"], 0);
    assert!(!first.0.contains("NEW:"));
    let done = finish(&host, &mut ctx);
    assert_eq!(done.1["correlation_progress"], 60);
    assert!(done.0.contains("NEW:"));
    ctx["area"]["width"] = json!(43);
    let resize = render(&host, &ctx);
    assert_eq!(resize.1["correlation_progress"], 60);
    assert!(resize.0.contains("NEW:"), "resize must preview immediately");
}
