//! Deterministic callback slicing, using the ordinary host budget throughout.
use super::*;
use serde_json::{Value as Json, json};

// The helpers in tests.rs are private to that sibling module.
fn make_host(sliced: bool) -> UiLuaHost {
    let host = UiLuaHost::new().expect("host");
    host.load_stdlib().expect("stdlib");
    host.lua
        .load(
            r#"
            clock = 0
            clock_step = 0
            redraws = 0
            rb.ui.monotonic_ms = function()
              clock = clock + clock_step
              return clock
            end
            local request_redraw = rb.ui.request_redraw
            rb.ui.request_redraw = function()
              redraws = redraws + 1
              request_redraw()
            end
            "#,
        )
        .exec()
        .unwrap();
    host.lua
        .globals()
        .set("clock_step", if sliced { 25 } else { 0 })
        .unwrap();
    host
}

fn context() -> Json {
    json!({
        "panel_id": "transcript", "area": {"width": 80, "height": 500},
        "scroll_offset": 0, "mode": "normal", "folds": {"first": true, "second": true},
        "state": {"transcript": {
            "messages": [
                {"id": "u", "role": "User", "content": [{"type": "text", "text": "Read both files and explain the differences in their contents."}]},
                {"id": "a", "role": "Assistant", "content": [
                    {"type": "thinking", "text": "Compare carefully\nThen summarize"},
                    {"type": "tool_use", "id": "first", "name": "read_file", "input": {"path": "alpha.txt"}},
                    {"type": "tool_use", "id": "second", "name": "read_file", "input": {"path": "beta.txt"}}
                ]},
                {"id": "r2", "role": "User", "content": [{"type": "tool_result", "tool_use_id": "second", "output": "BETA_RESULT"}]},
                {"id": "r1", "role": "User", "content": [{"type": "tool_result", "tool_use_id": "first", "output": "ALPHA_RESULT"}]},
                {"id": "end", "role": "Assistant", "content": [{"type": "text", "text": "These files differ."}]}
            ],
            "streaming": {"text": "", "thinking": "", "tool_uses": [], "waiting": false}
        }}
    })
}

fn render(host: &UiLuaHost, ctx: &Json) -> (String, Json) {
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
        .expect("render within normal budget");
    let panel = host
        .lua
        .load("return rb.ui.state.get_panel('transcript')")
        .eval::<Value>()
        .unwrap();
    (format!("{node:?}"), lua_value_to_json_serde(panel).unwrap())
}

fn redraws(host: &UiLuaHost) -> usize {
    host.lua.globals().get("redraws").unwrap()
}

fn assert_loading(panel: &Json, progress: (usize, usize), total: usize) {
    assert_eq!(
        panel["loading"], true,
        "must yield instead of rendering all history"
    );
    assert_eq!(panel["correlation_progress"], progress.0);
    assert_eq!(panel["loaded_messages"], progress.1);
    assert_eq!(panel["total_messages"], total);
    assert_eq!(panel["total_rows"], 0);
    let map = &panel["item_map"];
    assert!(
        map.as_array().is_some_and(Vec::is_empty)
            || map.as_object().is_some_and(serde_json::Map::is_empty),
        "no partial or stale navigation map: {map}"
    );
    assert_ne!(panel["item_map_unchanged"], true);
}

// Grouping is disabled in these fixtures: n correlation visits, then n row
// visits. The last correlation visit also starts the first row in that frame.
fn next_progress((correlated, loaded): (usize, usize), total: usize) -> (usize, usize) {
    if correlated < total - 1 {
        (correlated + 1, 0)
    } else {
        (total, loaded + 1)
    }
}

fn finish(host: &UiLuaHost, ctx: &Json, mut progress: (usize, usize)) -> (String, Json) {
    let total = ctx["state"]["transcript"]["messages"]
        .as_array()
        .unwrap()
        .len();
    for _ in 0..total * 2 {
        let before = redraws(host);
        let frame = render(host, ctx);
        let next = next_progress(progress, total);
        assert!(next > progress, "every frame must advance the build");
        progress = next;
        if progress.1 == total {
            assert_eq!(frame.1["correlation_progress"], total);
            assert_eq!(frame.1["loading"], false);
            assert!(frame.1["total_rows"].as_u64().unwrap() > 0);
            assert_eq!(redraws(host), before, "completion needs no further redraw");
            return frame;
        }
        assert_loading(&frame.1, progress, total);
        assert_eq!(redraws(host), before + 1);
    }
    panic!("expected an unfinished build")
}

fn assert_reference(actual: &(String, Json), reference: &(String, Json)) {
    assert_eq!(
        actual.0, reference.0,
        "all rows and styles must match unsliced rendering"
    );
    assert_eq!(actual.1["item_map"], reference.1["item_map"]);
    assert_eq!(actual.1["total_rows"], reference.1["total_rows"]);
    assert!(
        actual.1["total_rows"].as_u64().unwrap() < 500,
        "viewport contains every row"
    );
}

#[test]
fn history_loading_progress_matches_unsliced_and_warm_cache_needs_no_redraw() {
    let host = make_host(true);
    let ctx = context();
    let complete = finish(&host, &ctx, (0, 0));
    let reference = render(&make_host(false), &ctx);
    assert_reference(&complete, &reference);
    // Reversed result arrival must still nest each output under its own call.
    let alpha = complete.0.find("alpha.txt").unwrap();
    let alpha_result = complete.0.find("ALPHA_RESULT").unwrap();
    let beta = complete.0.find("beta.txt").unwrap();
    let beta_result = complete.0.find("BETA_RESULT").unwrap();
    assert!(alpha < alpha_result && alpha_result < beta && beta < beta_result);
    assert_eq!(complete.0.matches("ALPHA_RESULT").count(), 1);
    assert_eq!(complete.0.matches("BETA_RESULT").count(), 1);
    let before = redraws(&host);
    let warm = render(&host, &ctx);
    assert_eq!(warm.0, complete.0);
    assert_eq!(warm.1["loading"], false);
    assert_eq!(warm.1["item_map_unchanged"], true);
    assert_eq!(redraws(&host), before);
}

#[test]
fn history_loading_invalidates_pending_resize_theme_fold_append_and_rewind() {
    for change in ["resize", "theme", "fold", "append", "rewind"] {
        let host = make_host(true);
        let mut ctx = context();
        let mut progress = (0, 0);
        while progress != (5, 2) {
            progress = next_progress(progress, 5);
            assert_loading(&render(&host, &ctx).1, progress, 5);
        }
        let reference = make_host(false);
        match change {
            "resize" => ctx["area"]["width"] = json!(32),
            "theme" => {
                for h in [&host, &reference] {
                    h.lua.load("rb.ui.theme.set_theme('one-light')").exec().unwrap();
                }
            }
            "fold" => ctx["folds"]["first"] = json!(false),
            "append" => ctx["state"]["transcript"]["messages"].as_array_mut().unwrap().push(json!({
                "id": "new", "role": "User", "content": [{"type": "text", "text": "Appended while loading"}]
            })),
            "rewind" => ctx["state"]["transcript"]["messages"].as_array_mut().unwrap().truncate(3),
            _ => unreachable!(),
        }
        // Presentation changes and appends reuse completed correlation (an
        // append extends it) but restart the unfinished rows; a rewind must
        // restart correlation as well, never reuse maps.
        let restart = if change == "rewind" { (0, 0) } else { (5, 0) };
        let complete = finish(&host, &ctx, restart);
        assert_reference(&complete, &render(&reference, &ctx));
    }
}

#[test]
fn history_loading_clears_previously_published_map() {
    let host = make_host(false);
    let mut ctx = context();
    assert!(
        !render(&host, &ctx).1["item_map"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    host.lua.globals().set("clock_step", 25).unwrap();
    ctx["area"]["width"] = json!(35);
    assert_loading(&render(&host, &ctx).1, (5, 1), 5);
    let complete = finish(&host, &ctx, (5, 1));
    assert_reference(&complete, &render(&make_host(false), &ctx));
}

#[test]
fn history_loading_streaming_and_input_changes_do_not_restart_progress() {
    let host = make_host(true);
    let mut ctx = context();
    let mut progress = (1, 0);
    assert_loading(&render(&host, &ctx).1, progress, 5);
    for frame in 2..9 {
        ctx["state"]["transcript"]["streaming"]["text"] = json!(format!("Live text {frame}"));
        ctx["state"]["input"] = json!({"text": format!("Draft {frame}")});
        progress = next_progress(progress, 5);
        let before = redraws(&host);
        assert_loading(&render(&host, &ctx).1, progress, 5);
        assert_eq!(redraws(&host), before + 1);
    }
    assert_eq!(progress, (5, 4));
    let complete = finish(&host, &ctx, progress);
    assert_reference(&complete, &render(&make_host(false), &ctx));
    assert!(complete.0.contains("Live text 8"));
}

fn render_prepared(host: &UiLuaHost, ctx: &Json) -> (u16, String, Json) {
    let (prepare, renderer) = {
        let panels = host.registries.panels.lock().unwrap();
        let panel = panels.get("transcript").unwrap();
        (
            panel.prepare_id.clone().unwrap(),
            panel.renderer_id.clone().unwrap(),
        )
    };
    let state = host.json_to_value(&ctx["state"]).unwrap();
    let mut sizing = ctx.clone();
    sizing["area"]["height"] = json!(0);
    // An upper bound, deliberately larger than the eventual viewport.
    sizing["max_height"] = json!(30);
    let (rows, paint) = host
        .prepare_panel(&prepare, sizing, (&state, &Value::Nil, &Value::Nil))
        .unwrap();
    let (node, _) = host
        .call_panel_render_shared(
            &renderer,
            "transcript",
            ctx.clone(),
            &state,
            &Value::Nil,
            &Value::Nil,
            Some(&paint),
        )
        .unwrap();
    (
        rows,
        format!("{node:?}"),
        host.panel_state("transcript").unwrap(),
    )
}

#[test]
fn fitted_history_loading_and_resize_keep_final_viewport_and_atomic_map() {
    let host = make_host(true);
    let mut ctx = context();
    ctx["area"]["height"] = json!(12);
    let (rows, text, panel) = render_prepared(&host, &ctx);
    assert_eq!(
        rows,
        u16::MAX,
        "incomplete history cannot claim intrinsic size"
    );
    assert!(text.contains("Loading conversation"));
    assert_loading(&panel, (1, 0), 5);
    assert_eq!(panel["viewport_height"], 12);
    assert_eq!(redraws(&host), 1);

    let host = make_host(false);
    let long = (0..60)
        .map(|i| format!("visible row {i}\n"))
        .collect::<String>();
    ctx["state"]["transcript"]["messages"][4]["content"][0]["text"] = json!(long);
    render_prepared(&host, &ctx);
    host.lua.globals().set("clock_step", 25).unwrap();
    ctx["area"]["width"] = json!(35);
    let (rows, text, panel) = render_prepared(&host, &ctx);
    assert_eq!(rows, u16::MAX);
    assert!(!text.contains("Loading conversation"));
    assert_eq!(panel["viewport_height"], 12);
    let reference = render(&make_host(false), &ctx);
    assert_eq!(
        text, reference.0,
        "preview must fill and clip the final viewport"
    );
    assert!(panel["item_map"].as_array().is_none_or(Vec::is_empty));
}

fn text_message(id: &str, role: &str, text: &str) -> Json {
    json!({"id": id, "role": role, "content": [{"type": "text", "text": text}]})
}

fn tool_call(id: &str, name: &str, input: Json) -> Json {
    json!({"type": "tool_use", "id": id, "name": name, "input": input})
}

fn tool_result(id: &str, name: &str, output: &str) -> Json {
    json!({"type": "tool_result", "tool_use_id": id, "tool_name": name, "output": output, "is_error": false})
}

fn lines(prefix: &str, count: usize) -> String {
    (0..count)
        .map(|i| format!("{prefix} line {i}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// One step of a growing transcript: a message to append (or to put in
/// place of the last one) and the child start notice it carries, if any.
struct Step {
    message: Json,
    notice: Option<(&'static str, &'static str)>,
    replace_last: bool,
}

fn append(message: Json) -> Step {
    Step {
        message,
        notice: None,
        replace_last: false,
    }
}

// Twenty-four turns of prose and shell calls, with a read whose result
// lands six turns later, a nested agent run with a long collapsed result, an
// edit the user collapsed, two background spawn cards, a standalone start
// notice, and one message replaced in place.
fn growing_transcript() -> Vec<Step> {
    let mut steps = Vec::new();
    for t in 0..14 {
        steps.push(append(text_message(
            &format!("u{t}"),
            "User",
            &format!("Question {t}: what does module {t} do?"),
        )));
        let mut content = vec![
            json!({"type": "thinking", "text": format!("Think about {t}\nThen act")}),
            json!({"type": "text", "text": format!("Looking at **module {t}**.")}),
            tool_call(
                &format!("sh{t}"),
                "shell",
                json!({"command": format!("ls mod{t}")}),
            ),
        ];
        match t {
            3 => content.push(tool_call("late", "read_file", json!({"path": "late.txt"}))),
            5 => content.push(tool_call(
                "agent",
                "spawn",
                json!({"title": "Inspect", "task": "Inspect code", "agent": "explore"}),
            )),
            7 => content.push(tool_call(
                "edit",
                "edit_file",
                json!({"path": "a.rs", "old_string": "a", "new_string": "b"}),
            )),
            11 => content.extend([
                tool_call(
                    "bg-a",
                    "spawn",
                    json!({"title": "Inspect a", "background": true, "task": "a", "agent": "explore"}),
                ),
                tool_call(
                    "bg-b",
                    "spawn",
                    json!({"title": "Inspect b", "background": true, "task": "b", "agent": "explore"}),
                ),
            ]),
            _ => {}
        }
        steps.push(append(
            json!({"id": format!("a{t}"), "role": "Assistant", "content": content}),
        ));
        if t == 11 {
            steps.push(Step {
                message: text_message("notice-x", "System", "→ Inspect x started"),
                notice: Some(("notice-x", "run-x")),
                replace_last: false,
            });
        }
        let mut results = vec![tool_result(
            &format!("sh{t}"),
            "shell",
            &lines(&format!("out {t}"), 12),
        )];
        match t {
            6 => results.push(tool_result(
                "agent",
                "spawn",
                &lines("child agent said", 30),
            )),
            7 => results.push(tool_result("edit", "edit_file", "Edited a.rs")),
            9 => results.push(tool_result("late", "read_file", &lines("late file", 5))),
            12 => results.extend([
                tool_result(
                    "bg-b",
                    "spawn",
                    r#"{"spawn_id":"run-bg-b","status":"running"}"#,
                ),
                tool_result(
                    "bg-a",
                    "spawn",
                    r#"{"spawn_id":"run-bg-a","status":"running"}"#,
                ),
            ]),
            _ => {}
        }
        steps.push(append(
            json!({"id": format!("r{t}"), "role": "Tool", "content": results}),
        ));
        steps.push(append(text_message(
            &format!("e{t}"),
            "Assistant",
            &format!("Module {t} parses input.\n\n- it reads\n- it writes\n\n`done {t}`"),
        )));
        if t == 13 {
            steps.push(Step {
                message: text_message("e13", "Assistant", "Module 13 was replaced in place."),
                notice: None,
                replace_last: true,
            });
        }
    }
    steps
}

fn grouped_host(grouped: bool) -> UiLuaHost {
    let host = make_host(false);
    host.lua
        .load(format!(
            "require('rb.ui.panels.transcript').setup({{ group_background_agents = {grouped} }})
             ticks = 0
             local monotonic_ms = rb.ui.monotonic_ms
             rb.ui.monotonic_ms = function() ticks = ticks + 1; return monotonic_ms() end"
        ))
        .exec()
        .unwrap();
    host
}

#[test]
fn appending_one_message_at_a_time_matches_a_full_rebuild_at_every_step() {
    for grouped in [false, true] {
        let incremental = grouped_host(grouped);
        let rebuilding = grouped_host(grouped);
        let mut ctx = json!({
            "panel_id": "transcript", "area": {"width": 90, "height": 30000},
            "scroll_offset": 0, "mode": "normal", "folds": {"edit": false, "sh12": true},
            "state": {"session_id": "s", "transcript": {
                "messages": [], "child_start_notices": {},
                "streaming": {"text": "", "thinking": "", "tool_uses": [], "waiting": false}
            }}
        });
        let mut calls = std::collections::HashMap::new();
        for (
            step,
            Step {
                message,
                notice,
                replace_last,
            },
        ) in growing_transcript().into_iter().enumerate()
        {
            let transcript = &mut ctx["state"]["transcript"];
            let messages = transcript["messages"].as_array_mut().unwrap();
            if replace_last {
                *messages.last_mut().unwrap() = message.clone();
            } else {
                messages.push(message.clone());
            }
            let count = messages.len();
            if let Some((id, child)) = notice {
                transcript["child_start_notices"][id] = json!({"child_session_id": child});
            }
            // The earliest message an appended result reaches back to.
            let mut reach = count;
            for block in message["content"].as_array().into_iter().flatten() {
                match block["type"].as_str() {
                    Some("tool_use") => {
                        calls.insert(block["id"].as_str().unwrap().to_string(), count);
                    }
                    Some("tool_result") => {
                        reach = reach.min(calls[block["tool_use_id"].as_str().unwrap()]);
                    }
                    _ => {}
                }
            }

            // Build at a terminal's height (a preview fills at most the
            // viewport), then read every row back from the same caches.
            let mut small = ctx.clone();
            small["area"]["height"] = json!(40);
            incremental.lua.globals().set("ticks", 0).unwrap();
            let built = render(&incremental, &small);
            let ticks: usize = incremental.lua.globals().get("ticks").unwrap();
            let actual = render(&incremental, &ctx);
            assert_eq!(actual.1["item_map_unchanged"], true, "step {step}");
            // Reference: a new session id makes a host drop every cache and
            // rebuild; a fresh host now and then guards that shortcut.
            let mut scratch = ctx.clone();
            scratch["state"]["session_id"] = json!(format!("rebuild-{step}"));
            let reference = if step % 16 == 0 {
                render(&grouped_host(grouped), &scratch)
            } else {
                render(&rebuilding, &scratch)
            };
            assert_eq!(
                actual.0, reference.0,
                "rows differ after step {step} (grouped={grouped})"
            );
            assert_eq!(built.1["item_map"], reference.1["item_map"], "step {step}");
            assert_eq!(
                actual.1["total_rows"], reference.1["total_rows"],
                "step {step}"
            );
            assert_eq!(actual.1["loading"], false);
            assert!(
                reference.1["total_rows"].as_u64().unwrap() < 30000,
                "viewport holds every row"
            );
            // The slice clock is read once per message scanned or laid out:
            // an append touches what it added and what its results reach,
            // never the whole history.
            if !grouped && !replace_last && count > 1 {
                assert!(
                    ticks <= 2 * (count - reach) + 16,
                    "step {step}: {ticks} clock reads for {count} messages reaching back to {reach}"
                );
            }
        }
        let text = render(&incremental, &ctx).0;
        // The fixture exercises what it claims: collapsed output stays
        // hidden, the output the user opened is shown, the late result nests.
        assert!(
            !text.contains("child agent said line 29"),
            "agent output collapsed"
        );
        assert!(text.contains("out 12 line 5"), "opened shell output shown");
        assert!(
            !text.contains("out 13 line 5"),
            "default shell output collapsed"
        );
        assert!(text.contains("late.txt"));
        assert!(
            text.contains("Inspect x started"),
            "a standalone launch keeps its start notice"
        );
    }
}

// An append publishes only the new tail of the item map and Rust stitches it
// on. The map `get_panel` returns must equal a full rebuild's at every step.
#[test]
fn appends_publish_a_tail_that_stitches_to_the_full_map() {
    for grouped in [false, true] {
        let incremental = grouped_host(grouped);
        let rebuilding = grouped_host(grouped);
        incremental
            .lua
            .load(
                "tails, fulls, tail_entries = 0, 0, 0
                 local set_panel = rb.ui.state.set_panel
                 rb.ui.state.set_panel = function(id, value)
                   if id == 'transcript' and value.item_map_tail then
                     tails = tails + 1
                     tail_entries = tail_entries + #value.item_map_tail
                   elseif id == 'transcript' and value.item_map then
                     fulls = fulls + 1
                   end
                   return set_panel(id, value)
                 end",
            )
            .exec()
            .unwrap();
        let mut ctx = json!({
            "panel_id": "transcript", "area": {"width": 90, "height": 30000},
            "scroll_offset": 0, "mode": "normal", "folds": {"edit": false, "sh12": true},
            "state": {"session_id": "s", "transcript": {
                "messages": [], "child_start_notices": {},
                "streaming": {"text": "", "thinking": "", "tool_uses": [], "waiting": false}
            }}
        });
        let steps = growing_transcript();
        let total = steps.len();
        for (step, item) in steps.into_iter().enumerate() {
            let transcript = &mut ctx["state"]["transcript"];
            let messages = transcript["messages"].as_array_mut().unwrap();
            if item.replace_last {
                *messages.last_mut().unwrap() = item.message.clone();
            } else {
                messages.push(item.message.clone());
            }
            if let Some((id, child)) = item.notice {
                transcript["child_start_notices"][id] = json!({"child_session_id": child});
            }
            let actual = render(&incremental, &ctx);
            let mut scratch = ctx.clone();
            scratch["state"]["session_id"] = json!(format!("rebuild-{step}"));
            let reference = render(&rebuilding, &scratch);
            assert_eq!(
                actual.1["item_map"], reference.1["item_map"],
                "step {step} (grouped={grouped})"
            );
        }
        let tails: usize = incremental.lua.globals().get("tails").unwrap();
        let fulls: usize = incremental.lua.globals().get("fulls").unwrap();
        let entries: usize = incremental.lua.globals().get("tail_entries").unwrap();
        assert!(
            tails * 2 > total,
            "most appends take the tail path: {tails} tails, {fulls} fulls of {total} steps"
        );
        assert!(
            entries < tails * 8,
            "tails stay small: {entries} entries over {tails} publishes"
        );
    }
}

/// Forty messages of six lines; the transcript holds the last `held` of
/// them, with the rest counted in `earlier`.
fn paged_context(held: usize, height: u64) -> Json {
    let messages: Vec<Json> = (0..40)
        .map(|n| {
            let role = if n % 2 == 0 { "User" } else { "Assistant" };
            text_message(&format!("m{n}"), role, &lines(&format!("message {n}"), 6))
        })
        .collect();
    json!({
        "panel_id": "transcript", "area": {"width": 80, "height": height},
        "scroll_offset": 0, "mode": "insert", "folds": {},
        "state": {"session_id": "s", "transcript": {
            "messages": messages[40 - held..],
            "earlier": 40 - held,
            "streaming": {"text": "", "thinking": "", "tool_uses": [], "waiting": false}
        }}
    })
}

fn count_asks(host: &UiLuaHost) {
    host.lua
        .load(
            "asks = 0
             rb.ui.transcript.load_earlier = function() asks = asks + 1 end",
        )
        .exec()
        .unwrap();
}

fn asks(host: &UiLuaHost) -> usize {
    host.lua.globals().get("asks").unwrap()
}

/// The visible rows of a rendered node, as text.
fn visible(node: &str) -> Vec<String> {
    node.split("text: \"")
        .skip(1)
        .filter_map(|part| part.split('"').next())
        .filter(|text| text.contains("message ") || text.contains("earlier"))
        .map(str::to_string)
        .collect()
}

#[test]
fn earlier_messages_are_a_row_at_the_top_and_asked_for_when_it_shows() {
    let host = make_host(false);
    count_asks(&host);
    // At the bottom of a short window the top is far off: nothing is asked.
    let mut ctx = paged_context(10, 12);
    let (node, _) = render(&host, &ctx);
    assert!(!node.contains("earlier messages"), "{node}");
    assert_eq!(asks(&host), 0);
    // Scrolled to the top, the row shows and the panel asks.
    ctx["scroll_offset"] = json!(65535);
    let (node, _) = render(&host, &ctx);
    assert!(node.contains("↑ 30 earlier messages"), "{node}");
    assert!(node.contains("message 30 line 0"), "{node}");
    assert_eq!(asks(&host), 1);
    // A whole transcript has no row and asks nothing.
    let mut whole = paged_context(40, 12);
    whole["scroll_offset"] = json!(65535);
    let (node, _) = render(&host, &whole);
    assert!(!node.contains("earlier"), "{node}");
    assert_eq!(asks(&host), 1);
}

/// A reader scrolled up in the tail when the earlier messages land keeps
/// the rows they were reading: no frame blanks to a loading line, and the
/// finished index shows the same rows.
#[test]
fn a_page_of_earlier_messages_keeps_the_rows_on_screen() {
    let host = make_host(false);
    let mut ctx = paged_context(10, 12);
    ctx["scroll_offset"] = json!(30);
    let (before, panel) = render(&host, &ctx);
    ctx["scroll_offset"] = panel["scroll"]["offset"].clone();
    let reading = visible(&before);
    assert!(
        reading.iter().any(|row| row.contains("message 3")),
        "{reading:?}"
    );

    // The page lands. The build is sliced, as in a long session.
    host.lua.globals().set("clock_step", 25).unwrap();
    let whole = paged_context(40, 12);
    ctx["state"] = whole["state"].clone();
    let mut frames = 0;
    loop {
        let (node, panel) = render(&host, &ctx);
        assert!(
            !node.contains("Loading conversation"),
            "frame {frames}: {node}"
        );
        // The sliced preview may fill the window over a few frames, from the
        // row the reader was on.
        let rows = visible(&node);
        assert!(
            !rows.is_empty() && reading.starts_with(&rows),
            "frame {frames}: {rows:?}"
        );
        ctx["scroll_offset"] = panel["scroll"]["offset"].clone();
        frames += 1;
        if panel["loading"] == false {
            assert_eq!(rows, reading);
            break;
        }
        assert!(frames < 400, "the index never finished");
    }
    assert!(frames > 1, "the build was sliced");
}

/// A page and a message appended before the next frame: the page is still
/// taken as earlier messages, and the reader keeps their rows.
#[test]
fn a_page_and_an_append_in_one_frame_keep_the_rows_on_screen() {
    let host = make_host(false);
    let mut ctx = paged_context(10, 12);
    ctx["scroll_offset"] = json!(30);
    let (before, panel) = render(&host, &ctx);
    ctx["scroll_offset"] = panel["scroll"]["offset"].clone();
    let reading = visible(&before);

    host.lua.globals().set("clock_step", 25).unwrap();
    let mut whole = paged_context(40, 12);
    whole["state"]["transcript"]["messages"]
        .as_array_mut()
        .unwrap()
        .push(text_message("m40", "User", &lines("message 40", 6)));
    ctx["state"] = whole["state"].clone();
    let mut frames = 0;
    loop {
        let (node, panel) = render(&host, &ctx);
        assert!(
            !node.contains("Loading conversation"),
            "frame {frames}: {node}"
        );
        let rows = visible(&node);
        assert!(
            !rows.is_empty() && reading.starts_with(&rows),
            "frame {frames}: {rows:?}"
        );
        ctx["scroll_offset"] = panel["scroll"]["offset"].clone();
        frames += 1;
        if panel["loading"] == false {
            assert_eq!(rows, reading);
            break;
        }
        assert!(frames < 400, "the index never finished");
    }
}
