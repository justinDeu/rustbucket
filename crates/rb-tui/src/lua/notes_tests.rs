//! Lua-side tests for notes: the reminder card and the mark on a tool call a
//! hook changed.

use super::*;

fn host() -> UiLuaHost {
    let host = UiLuaHost::new().expect("UiLuaHost::new ok");
    host.load_stdlib().expect("load_stdlib ok");
    // These assertions inspect the finished layout. A busy host can use
    // the entire 20 ms history slice between two messages. Freeze only the
    // Lua slice clock, as in history_loading_tests; the host watchdog stays on.
    host.lua
        .load("rb.ui.monotonic_ms = function() return 0 end")
        .exec()
        .unwrap();
    host
}

/// Every `text` field of a rendered tree, one per line.
fn texts(node: &RenderNode) -> String {
    fn walk(value: &serde_json::Value, out: &mut Vec<String>) {
        match value {
            serde_json::Value::Object(map) => {
                if let Some(spans) = map.get("spans").and_then(|value| value.as_array()) {
                    out.push(
                        spans
                            .iter()
                            .filter_map(|span| span.get("text").and_then(|text| text.as_str()))
                            .collect::<String>(),
                    );
                    return;
                }
                if let Some(serde_json::Value::String(text)) = map.get("text") {
                    out.push(text.clone());
                }
                for (key, child) in map {
                    if key != "text" {
                        walk(child, out);
                    }
                }
            }
            serde_json::Value::Array(items) => items.iter().for_each(|i| walk(i, out)),
            _ => {}
        }
    }
    let mut out = Vec::new();
    walk(&serde_json::to_value(node).expect("serialize"), &mut out);
    out.join("\n")
}

#[test]
fn a_note_card_says_what_it_is_about_who_sent_it_and_how_it_starts() {
    let host = host();
    let node = host
        .call_renderer(
            "renderer.content.reminder.render",
            serde_json::json!({
                "type": "reminder",
                "source": "client:ci",
                "kind": "build",
                "key": "client:ci.build",
                "text": "one\ntwo\nthree\nfour\nfive\nsix",
                "attach": "call_7",
                "lifetime": "cleared",
                "untrusted": true
            }),
            serde_json::json!({ "width": 80 }),
        )
        .expect("the note renders");
    let text = texts(&node);
    for part in [
        "build",
        "client:ci",
        "on call_7",
        "this turn only",
        "untrusted",
        "one",
        "four",
        "2 more lines",
    ] {
        assert!(text.contains(part), "missing {part}: {text}");
    }
    assert!(!text.contains("five"), "{text}");
}

#[test]
fn a_plain_note_card_has_no_extra_marks() {
    let host = host();
    let node = host
        .call_renderer(
            "renderer.content.reminder.render",
            serde_json::json!({
                "type": "reminder", "source": "core", "kind": "job",
                "key": "core.job.job_1", "text": "The build finished."
            }),
            serde_json::json!({}),
        )
        .expect("the note renders");
    let text = texts(&node);
    assert!(text.contains("job") && text.contains("core"), "{text}");
    assert!(text.contains("The build finished."), "{text}");
    for absent in ["this turn only", "untrusted", "on ", "more line"] {
        assert!(!text.contains(absent), "{absent}: {text}");
    }
}

#[test]
fn a_tool_call_a_hook_changed_names_the_hooks() {
    let host = host();
    let render = |result: serde_json::Value| {
        let node = host
            .call_renderer(
                "renderer.content.tool_use.render",
                serde_json::json!({
                    "type": "tool_use", "id": "call_1", "name": "shell",
                    "input": { "command": "ls" }
                }),
                serde_json::json!({ "tool_status": "ok", "result": result }),
            )
            .expect("the call renders");
        texts(&node)
    };
    let changed = render(serde_json::json!({
        "type": "tool_result", "tool_use_id": "call_1", "output": "a.txt",
        "modified_by": ["user:tool.result:1", "project:tool.call:2"]
    }));
    assert!(
        changed.contains("changed by user:tool.result:1, project:tool.call:2"),
        "{changed}"
    );
    let own = render(serde_json::json!({
        "type": "tool_result", "tool_use_id": "call_1", "output": "a.txt"
    }));
    assert!(!own.contains("changed by"), "{own}");
}

#[test]
fn a_note_message_shows_in_the_transcript_where_it_went_in() {
    let host = host();
    let renderer = {
        let panels = host.registries.panels.lock().unwrap();
        panels
            .get("transcript")
            .and_then(|panel| panel.renderer_id.clone())
            .expect("transcript panel renderer")
    };
    let node = host
        .call_panel_render(
            &renderer,
            serde_json::json!({
                "panel_id": "transcript",
                "area": { "width": 80, "height": 24 },
                "scroll_offset": 0,
                "mode": "normal",
                "folds": {},
                "state": {
                    "transcript": {
                        "messages": [
                            { "id": "u1", "role": "User", "content": [{ "type": "text", "text": "build it" }], "created_at": 1 },
                            { "id": "a1", "role": "Assistant", "content": [{ "type": "text", "text": "Started." }], "created_at": 2 },
                            { "id": "n1", "role": "Note", "content": [{
                                "type": "reminder", "source": "core", "kind": "job",
                                "key": "core.job.job_1", "text": "The build finished."
                            }], "created_at": 3 }
                        ],
                        "streaming": {
                            "text": "", "thinking": "", "tool_uses": [],
                            "waiting": false, "tools_executing": false
                        }
                    }
                }
            }),
        )
        .expect("panel render ok");
    let text = texts(&node);
    let started = text.find("Started.").expect("the reply");
    let note = text.find("The build finished.").expect("the note");
    assert!(started < note, "{text}");
}

#[test]
fn compact_shell_keeps_header_tail_counts_and_attribution_when_opened() {
    let host = host();
    for open in [false, true] {
        let node = host.call_renderer(
            "renderer.content.tool_use.render",
            serde_json::json!({"type":"tool_use", "id":"c", "name":"shell", "input":{"command":"test 中文"}}),
            serde_json::json!({"width":80, "fold":{"open":open}, "result":{
                "is_error":true, "output":"status: 2\nstdout:\nfirst\n\nthird\nfourth\nfifth\n\n\nstderr:\n<empty>",
                "modified_by":["project:hook"], "display":{"auto_approval":{"reviewer":"reviewer"}}
            }}),
        ).expect("compact shell renders");
        let text = texts(&node);
        for part in [
            "Ran test 中文",
            "error",
            "exit 2",
            "changed by project:hook",
            "Auto-classifier approved",
            "reviewer",
        ] {
            assert!(text.contains(part), "{part}: {text}");
        }
        if open {
            assert!(text.contains("first"), "{text}");
            assert!(!text.contains("2 more lines"), "{text}");
        } else {
            // Five real lines, including a blank, with only the final three shown.
            assert!(!text.contains("first"), "{text}");
            assert!(text.contains("2 more lines"), "{text}");
        }
    }
    let pending = host
        .call_renderer(
            "renderer.content.tool_use.render",
            serde_json::json!({"id":"pending", "name":"shell", "input":{"command":"echo hello"}}),
            serde_json::json!({"width":80}),
        )
        .unwrap();
    assert!(texts(&pending).contains("Running echo hello"));
}

fn compact_transcript(
    host: &UiLuaHost,
    messages: serde_json::Value,
    folds: serde_json::Value,
    width: u16,
) -> RenderNode {
    let renderer = host
        .registries
        .panels
        .lock()
        .unwrap()
        .get("transcript")
        .and_then(|panel| panel.renderer_id.clone())
        .unwrap();
    host.call_panel_render(
        &renderer,
        serde_json::json!({
            "panel_id":"transcript", "area":{"width":width,"height":200}, "scroll_offset":0,
            "mode":"normal", "folds":folds, "state":{"transcript":{"messages":messages,
            "streaming":{"text":"", "thinking":"", "tool_uses":[], "waiting":false}}}
        }),
    )
    .unwrap()
}

fn transcript_with_streaming(
    host: &UiLuaHost,
    messages: serde_json::Value,
    folds: serde_json::Value,
    width: u16,
    streaming: serde_json::Value,
) -> RenderNode {
    let renderer = host
        .registries
        .panels
        .lock()
        .unwrap()
        .get("transcript")
        .and_then(|panel| panel.renderer_id.clone())
        .unwrap();
    host.call_panel_render(
        &renderer,
        serde_json::json!({
            "panel_id":"transcript", "area":{"width":width,"height":200}, "scroll_offset":0,
            "mode":"normal", "folds":folds, "state":{"transcript":{"messages":messages,
            "streaming":streaming}}
        }),
    )
    .unwrap()
}

/// The rows of a rendered panel that carry spans, in order, with the spans of
/// each row joined. One entry per drawn line.
fn lines(node: &RenderNode) -> Vec<String> {
    texts(node).split('\n').map(str::to_string).collect()
}

#[test]
fn exploration_groups_keep_child_folds_errors_and_chronology() {
    let host = host();
    let messages = serde_json::json!([
        {"id":"a", "role":"Assistant", "created_at":1, "content":[
            {"type":"tool_use", "id":"r", "name":"read_file", "input":{"path":"中文.rs"}},
            {"type":"tool_use", "id":"g", "name":"grep", "input":{"pattern":"needle"}},
            {"type":"text", "text":"boundary"},
            {"type":"tool_use", "id":"l", "name":"glob", "input":{"pattern":"*.rs"}}
        ]},
        {"id":"results", "role":"User", "created_at":2, "content":[
            {"type":"tool_result", "tool_use_id":"r", "tool_name":"read_file", "output":"file details"},
            {"type":"tool_result", "tool_use_id":"g", "tool_name":"grep", "is_error":true, "output":"search failed"},
            {"type":"tool_result", "tool_use_id":"l", "tool_name":"glob", "output":"listing"}
        ]}
    ]);
    let closed = texts(&compact_transcript(
        &host,
        messages.clone(),
        serde_json::json!({}),
        80,
    ));
    assert!(closed.contains("Explored · error"), "{closed}");
    assert!(closed.contains("search failed"), "{closed}");
    assert!(!closed.contains("file details"), "{closed}");
    assert!(closed.find("Read").unwrap() < closed.find("Search").unwrap());
    assert!(closed.find("Search").unwrap() < closed.find("boundary").unwrap());
    assert!(closed.find("boundary").unwrap() < closed.find("List").unwrap());
    let state = host
        .lua
        .load("return rb.ui.state.get_panel('transcript')")
        .eval::<Value>()
        .unwrap();
    let state = lua_value_to_json_serde(state).unwrap();
    let items = state["item_map"].as_array().unwrap();
    let read = items.iter().find(|item| item["item_id"] == "r").unwrap();
    let grep = items.iter().find(|item| item["item_id"] == "g").unwrap();
    assert_eq!(read["fold_id"], "r");
    assert_eq!(grep["fold_id"], "g");
    assert!(read["end_row"].as_u64().unwrap() <= grep["start_row"].as_u64().unwrap());
    let opened = texts(&compact_transcript(
        &host,
        messages.clone(),
        serde_json::json!({"r":true}),
        80,
    ));
    assert!(opened.contains("file details"), "{opened}");
    assert!(opened.contains("Explored · error"), "{opened}");
    for width in [1, 4, 12] {
        let node = compact_transcript(&host, messages.clone(), serde_json::json!({}), width);
        assert!(!texts(&node).contains("unknown content block"));
    }
}

#[test]
fn steering_context_is_hidden_only_from_presentation() {
    let host = host();
    let messages = serde_json::json!([
        {"id":"hidden", "role":"Note", "created_at":1, "content":[
            {"type":"reminder", "source":"core", "kind":"steering_context", "text":"model-only context"}]},
        {"id":"visible", "role":"Note", "created_at":2, "content":[
            {"type":"reminder", "source":"core", "kind":"job", "text":"visible job"}]},
        {"id":"user", "role":"User", "created_at":3, "content":[
            {"type":"text", "text":"steering_context is ordinary user text"}]}
    ]);
    let text = texts(&compact_transcript(
        &host,
        messages,
        serde_json::json!({}),
        80,
    ));
    assert!(!text.contains("model-only context"), "{text}");
    assert!(text.contains("visible job"), "{text}");
    assert!(
        text.contains("steering_context is ordinary user text"),
        "{text}"
    );
    let hidden = host
        .call_renderer(
            "renderer.content.reminder.render",
            serde_json::json!({"kind":"steering_context", "source":"core", "text":"model-only"}),
            serde_json::json!({}),
        )
        .unwrap();
    assert!(texts(&hidden).is_empty());
}

#[test]
fn selfdev_reload_notice_stays_pending_until_final_outcome() {
    let host = host();
    let block = serde_json::json!({"type":"tool_use", "id":"reload-ui", "name":"selfdev_reload", "input":{"binary":"/rustbucket"}});
    for (phase, title) in [
        ("pending", "Reloading the daemon"),
        ("parked", "Reloading the daemon"),
        ("complete", "Daemon reloaded"),
        ("error", "Reload failed"),
    ] {
        let result = serde_json::json!({"output":"completed outcome details", "is_error":phase == "error",
            "display":{"source":"rustbucket", "kind":"selfdev_reload", "phase":phase}});
        let node = host
            .call_renderer(
                "renderer.content.tool_use.render",
                block.clone(),
                serde_json::json!({"width":80,"result":result}),
            )
            .unwrap();
        let text = texts(&node);
        assert!(text.contains("rb ·") && text.contains(title), "{text}");
        assert_eq!(
            text.contains("completed outcome details"),
            phase != "pending" && phase != "parked",
            "{text}"
        );
        assert!(!text.contains("queued"), "{text}");
    }
}

/// A group of three exploration children whose results make one child wrap at
/// a narrow width (an error suffix on the header, long output lines in an open
/// fold).
fn exploration_group_messages() -> serde_json::Value {
    serde_json::json!([
        {"id":"a", "role":"Assistant", "created_at":1, "content":[
            {"type":"tool_use", "id":"r", "name":"read_file", "input":{"path":"src/main.rs"}},
            {"type":"tool_use", "id":"g", "name":"grep", "input":{"pattern":"needle"}},
            {"type":"tool_use", "id":"l", "name":"glob", "input":{"pattern":"*.rs"}}
        ]},
        {"id":"results", "role":"User", "created_at":2, "content":[
            {"type":"tool_result", "tool_use_id":"r", "tool_name":"read_file",
             "output":"1\tfn main() {}\n2\tlet wrapped = 1;"},
            {"type":"tool_result", "tool_use_id":"g", "tool_name":"grep", "is_error":true,
             "output":"grep: no such file or directory to search in"},
            {"type":"tool_result", "tool_use_id":"l", "tool_name":"glob", "output":"listing"}
        ]}
    ])
}

/// The rows a group's children drew: from the first child's header (the
/// heading's own wrapped continuations, if any, come before it) to the end of
/// the rendered panel.
fn group_rows(lines: &[String]) -> &[String] {
    let first_child = lines
        .iter()
        .position(|line| line.contains("└ Read"))
        .expect("the first child's header");
    &lines[first_child..]
}

/// Every row of a group child starts with the reserved cursor gutter (one
/// blank) and then either the connector the first child's first row carries
/// (`  └ `) or the continuation indent (`    `).
fn guttered(row: &str) -> bool {
    let Some(rest) = row.strip_prefix(' ') else {
        return false;
    };
    rest.starts_with("  └ ") || rest.starts_with("    ")
}

#[test]
fn exploration_groups_keep_the_gutter_on_every_child() {
    let host = host();
    let messages = exploration_group_messages();

    // Closed folds, wide: each child's own header row carries the connector,
    // not only the first child's.
    let closed = lines(&compact_transcript(
        &host,
        messages.clone(),
        serde_json::json!({}),
        80,
    ));
    for header in ["Read src/main.rs", "Search needle · error", "List *.rs"] {
        let row = group_rows(&closed)
            .iter()
            .find(|line| line.contains(header))
            .unwrap_or_else(|| panic!("{header} missing: {closed:?}"));
        assert!(
            row.strip_prefix(' ').unwrap_or(row).starts_with("  └ "),
            "{header} has no gutter: {closed:?}"
        );
    }

    // Narrow width wraps children across rows (the error suffix spills, an
    // output line breaks). Every row of the group, wrapped continuations
    // included, keeps the gutter, and a wrapped continuation carries the
    // indent, not the connector.
    for width in [30u16, 24, 16] {
        let wrapped = lines(&compact_transcript(
            &host,
            messages.clone(),
            serde_json::json!({}),
            width,
        ));
        let rows = group_rows(&wrapped);
        assert!(!rows.is_empty(), "no group rows at width {width}");
        for row in rows {
            assert!(
                guttered(row),
                "unguttered row at width {width}: {row:?} in {wrapped:?}"
            );
        }
        if width == 24 {
            // The error suffix spills the header: `Search needle ·` wraps and
            // `error` lands on its own row.
            let continuation = rows
                .iter()
                .find(|line| line.trim() == "error")
                .unwrap_or_else(|| panic!("no wrapped continuation at width {width}: {wrapped:?}"));
            assert!(
                continuation
                    .strip_prefix(' ')
                    .unwrap_or(continuation)
                    .starts_with("    "),
                "a wrapped continuation carries the connector: {wrapped:?}"
            );
        }
    }

    // An open fold shows the wrapped output lines of a child; those rows keep
    // the gutter too, and the streaming group draws the same shape.
    let open = lines(&compact_transcript(
        &host,
        messages.clone(),
        serde_json::json!({"r":true, "g":true}),
        30,
    ));
    for row in group_rows(&open) {
        assert!(
            guttered(row),
            "unguttered open-fold row: {row:?} in {open:?}"
        );
    }
    let streaming = serde_json::json!({
        "text":"", "thinking":"", "tool_uses":[
            {"id":"r", "name":"read_file", "input":{"path":"src/main.rs"}},
            {"id":"g", "name":"grep", "input":{"pattern":"needle"}},
            {"id":"l", "name":"glob", "input":{"pattern":"*.rs"}}
        ],
        "blocks":[
            {"type":"tool_use", "index":1},
            {"type":"tool_use", "index":2},
            {"type":"tool_use", "index":3}
        ],
        "waiting":false, "tools_executing":true});
    let streamed = lines(&transcript_with_streaming(
        &host,
        serde_json::json!([]),
        serde_json::json!({}),
        24,
        streaming,
    ));
    assert!(
        streamed.iter().any(|line| line.contains("Exploring")),
        "{streamed:?}"
    );
    for header in ["Read src/main.rs", "Search needle", "List *.rs"] {
        let row = group_rows(&streamed)
            .iter()
            .find(|line| line.contains(header))
            .unwrap_or_else(|| panic!("{header} missing while streaming: {streamed:?}"));
        assert!(
            row.strip_prefix(' ').unwrap_or(row).starts_with("  └ "),
            "{header} has no gutter while streaming: {streamed:?}"
        );
    }
}
