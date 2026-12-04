//! Lua-side tests for live shell output and background jobs: the live tail
//! under a running call, the job notice card, the status line count and the
//! `/jobs` command.

use super::*;

fn host() -> UiLuaHost {
    let host = UiLuaHost::new().expect("UiLuaHost::new ok");
    host.load_stdlib().expect("load_stdlib ok");
    host
}

/// Every `text` field of a rendered tree, one per line.
fn texts(node: &RenderNode) -> String {
    fn walk(value: &serde_json::Value, out: &mut Vec<String>) {
        match value {
            serde_json::Value::Object(map) => {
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

fn transcript_renderer_id(host: &UiLuaHost) -> String {
    let panels = host.registries.panels.lock().unwrap();
    panels
        .get("transcript")
        .and_then(|panel| panel.renderer_id.clone())
        .expect("transcript panel renderer")
}

fn shell_call_transcript() -> serde_json::Value {
    serde_json::json!([
        { "id": "u1", "role": "User", "content": [{ "type": "text", "text": "build it" }], "created_at": 1 },
        { "id": "a1", "role": "Assistant", "content": [
            { "type": "tool_use", "id": "call-1", "name": "shell", "input": { "command": "make all" } }
        ], "created_at": 2 }
    ])
}

fn render_transcript(host: &UiLuaHost, live_output: serde_json::Value) -> String {
    let node = host
        .call_panel_render(
            &transcript_renderer_id(host),
            serde_json::json!({
                "panel_id": "transcript",
                "area": { "width": 80, "height": 24 },
                "scroll_offset": 0,
                "mode": "normal",
                "folds": {},
                "state": {
                    "transcript": {
                        "messages": shell_call_transcript(),
                        "streaming": {
                            "text": "", "thinking": "", "tool_uses": [],
                            "waiting": false, "tools_executing": true,
                            "live_output": live_output
                        }
                    }
                }
            }),
        )
        .expect("panel render ok");
    texts(&node)
}

#[test]
fn the_live_tail_shows_under_the_running_call() {
    let host = host();
    let text = render_transcript(
        &host,
        serde_json::json!([{
            "tool_use_id": "call-1",
            "lines": ["compiling a", "compiling b"],
            "partial": "linking",
            "skipped": false
        }]),
    );
    // Spans of one command sit on separate lines in `texts`: join them.
    let text = text.replace('\n', "");
    assert!(text.contains("make all"), "{text}");
    for line in ["compiling a", "compiling b", "linking"] {
        assert!(text.contains(line), "missing {line:?} in:\n{text}");
    }
    let call_at = text.find("make all").unwrap();
    let tail_at = text.find("compiling a").unwrap();
    assert!(call_at < tail_at, "the tail sits below the call:\n{text}");
}

#[test]
fn only_the_last_lines_of_a_long_tail_show() {
    let host = host();
    let lines: Vec<String> = (1..=12).map(|i| format!("row {i}")).collect();
    let text = render_transcript(
        &host,
        serde_json::json!([{
            "tool_use_id": "call-1",
            "lines": lines,
            "partial": "",
            "skipped": false
        }]),
    );
    assert!(text.contains("row 12"), "{text}");
    assert!(!text.contains("row 1\n"), "the head is cut:\n{text}");
    assert!(text.contains("…"), "a cut tail says so:\n{text}");
}

#[test]
fn no_live_output_leaves_the_transcript_as_it_was() {
    let host = host();
    let with_empty = render_transcript(&host, serde_json::json!([]));
    assert!(with_empty.replace('\n', "").contains("make all"));
    assert!(!with_empty.contains("⎿"), "{with_empty}");
}

#[test]
fn a_job_notice_card_names_the_job_the_outcome_and_the_tail() {
    let host = host();
    let node = host
        .call_renderer(
            "renderer.content.job_notice.render",
            serde_json::json!({
                "type": "job_notice",
                "id": "job_ab12cd",
                "command": "npm run build",
                "status": "exited",
                "exit_code": 2,
                "log_path": "/x/job_ab12cd.log",
                "last_output": "error: boom\nfailed",
                "elapsed_seconds": 75
            }),
            serde_json::json!({}),
        )
        .expect("job notice renders");
    let text = texts(&node);
    assert!(text.contains("job_ab12cd"), "{text}");
    assert!(text.contains("exited (code 2)"), "{text}");
    assert!(text.contains("1m15s"), "{text}");
    assert!(text.contains("npm run build"), "{text}");
    assert!(text.contains("error: boom"), "{text}");
}

#[test]
fn spawn_cards_show_short_focus_instead_of_task_or_json() {
    let host = host();
    let call = host.call_renderer(
        "renderer.content.tool_use.render",
        serde_json::json!({
            "type": "tool_use", "name": "spawn", "id": "call-1",
            "input": { "agent": "reviewer", "title": "Review auth", "task": "token=secret /private/data" }
        }),
        serde_json::json!({}),
    ).expect("spawn card");
    let text = texts(&call);
    assert!(text.contains("Review auth"), "{text}");
    assert!(
        !text.contains("secret") && !text.contains("private"),
        "{text}"
    );

    for title in ["api_key=secret", "https://secret.invalid", "/private/token"] {
        let call = host
            .call_renderer(
                "renderer.content.tool_use.render",
                serde_json::json!({
                    "type": "tool_use", "name": "spawn", "id": "call-sensitive",
                    "input": { "title": title, "task": "Inspect parser" }
                }),
                serde_json::json!({}),
            )
            .expect("sensitive title card");
        let text = texts(&call);
        assert!(text.contains("Inspect parser"), "{text}");
        assert!(!text.contains(title), "{text}");
    }
    let call = host
        .call_renderer(
            "renderer.content.tool_use.render",
            serde_json::json!({
                "type": "tool_use", "name": "spawn", "id": "call-legacy",
                "input": { "task": "Inspect parser api_key=secret" }
            }),
            serde_json::json!({}),
        )
        .expect("legacy card without title");
    let text = texts(&call);
    assert!(text.contains("Inspect parser"), "{text}");
    assert!(!text.contains("secret"), "{text}");
    let call = host
        .call_renderer(
            "renderer.content.tool_use.render",
            serde_json::json!({
                "type": "tool_use", "name": "spawn", "id": "call-no-metadata",
                "input": { "task": "api_key=secret" }
            }),
            serde_json::json!({}),
        )
        .expect("card without safe metadata");
    let text = texts(&call);
    assert!(text.contains("Agent task"), "{text}");
    assert!(!text.contains("secret"), "{text}");

    let result = host.call_renderer(
        "renderer.content.tool_result.render",
        serde_json::json!({
            "type": "tool_result", "tool_name": "wait", "tool_use_id": "call-2",
            "output": r#"{"spawn_id":"child-uuid","alias":"review-auth","status":"cancelled","is_error":true,"elapsed_seconds":3,"output":"stopped"}"#
        }),
        serde_json::json!({}),
    ).expect("status card");
    let text = texts(&result);
    assert!(
        text.contains("review-auth") && text.contains("stopped"),
        "{text}"
    );
    assert!(
        !text.contains("child-uuid") && !text.contains("spawn_id"),
        "{text}"
    );
    for output in [
        r#"{"spawns":[{"spawn_id":"uuid1","alias":"review-auth","status":"completed","is_error":false,"elapsed_seconds":1,"output":"done"},{"spawn_id":"uuid2","alias":"review-parser","status":"failed","is_error":true,"elapsed_seconds":2,"output":"oops"}],"still_running":0}"#,
        "[harness: untrusted text]\n{\"spawn_id\":\"uuid1\",\"alias\":\"review-auth\",\"status\":\"completed\"}",
    ] {
        let card = host.call_renderer(
            "renderer.content.tool_result.render",
            serde_json::json!({ "type": "tool_result", "tool_name": "wait", "tool_use_id": "call-3", "output": output }),
            serde_json::json!({}),
        ).expect("wait card");
        let text = texts(&card);
        assert!(text.contains("review-auth"), "{text}");
        assert!(
            !text.contains("uuid1") && !text.contains("spawn_id"),
            "{text}"
        );
    }
}

#[test]
fn an_agent_notice_card_names_the_agent_the_outcome_and_the_reply() {
    let host = host();
    let node = host
        .call_renderer(
            "renderer.content.agent_notice.render",
            serde_json::json!({
                "type": "agent_notice",
                "id": "c1",
                "agent": "explore",
                "focus": "Inspect parser",
                "child_session_id": "c1",
                "status": "completed",
                "output": "The parser is in src/parse.rs.\nIt is small.",
                "elapsed_seconds": 75
            }),
            serde_json::json!({}),
        )
        .expect("agent notice renders");
    let text = texts(&node);
    assert!(text.contains("Inspect parser"), "{text}");
    assert!(!text.contains("c1"), "{text}");
    assert!(text.contains("finished after 1m15s"), "{text}");
    assert!(text.contains("The parser is in src/parse.rs."), "{text}");
    let cancelled = host
        .call_renderer(
            "renderer.content.agent_notice.render",
            serde_json::json!({
                "type": "agent_notice", "id": "c1", "agent": "explore",
                "child_session_id": "c1", "status": "cancelled", "output": "",
                "elapsed_seconds": 3
            }),
            serde_json::json!({}),
        )
        .expect("renders");
    assert!(texts(&cancelled).contains("was cancelled"));
}

#[test]
fn a_job_the_user_stopped_reads_as_stopped() {
    let host = host();
    let node = host
        .call_renderer(
            "renderer.content.job_notice.render",
            serde_json::json!({
                "type": "job_notice", "id": "job_1", "command": "sleep 99",
                "status": "killed", "log_path": "/l", "elapsed_seconds": 3
            }),
            serde_json::json!({}),
        )
        .expect("renders");
    assert!(texts(&node).contains("stopped"));
}

#[test]
fn the_status_line_counts_running_jobs_and_hides_at_zero() {
    let host = host();
    let one = host
        .call_statusline_segment(
            "statusline.segment.jobs.render",
            serde_json::json!({ "jobs": { "items": [], "running_count": 1 } }),
        )
        .expect("segment");
    assert_eq!(one.text, "jobs:1");
    let three = host
        .call_statusline_segment(
            "statusline.segment.jobs.render",
            serde_json::json!({ "jobs": { "items": [], "running_count": 3 } }),
        )
        .expect("segment");
    assert_eq!(three.text, "jobs:3");
    let none = host.call_statusline_segment(
        "statusline.segment.jobs.render",
        serde_json::json!({ "jobs": { "items": [], "running_count": 0 } }),
    );
    assert!(none.is_err() || none.unwrap().text.is_empty());
}

#[test]
fn the_default_status_line_includes_the_jobs_segment() {
    let host = host();
    let rendered: Value = host
        .lua
        .load(
            r#"
                return rb.ui.statusline.render("default", {
                  ui = { mode = "insert" },
                  provider = { current = "p" },
                  model = { current = "m" },
                  permission = { current_mode = "regular" },
                  usage = {}, teams = { by_id = {}, messages = {} },
                  pipelines = {}, transcript = {}, diagnostics = {},
                  jobs = { items = {}, running_count = 2 },
                })
            "#,
        )
        .eval()
        .expect("statusline render ok");
    let node = render_node_from_lua_value(rendered).expect("render node ok");
    assert!(texts(&node).contains("jobs:2"), "{}", texts(&node));
}

#[test]
fn jobs_command_opens_the_view_and_asks_for_the_list() {
    let host = host();
    let result = host
        .call_command(
            "command.jobs.run",
            serde_json::json!({ "session_id": "s1", "args": [] }),
        )
        .expect("call /jobs");
    let CommandResult::Ipc(value) = result else {
        panic!("expected an IPC result, got {result:?}");
    };
    assert_eq!(
        value,
        serde_json::json!({ "ListJobs": { "session_id": "s1" } })
    );
    assert!(
        host.registries
            .effects
            .drain()
            .iter()
            .any(|effect| matches!(effect, crate::lua::UiEffect::WinOpen(_)))
    );
}

#[test]
fn jobs_kill_command_sends_a_typed_kill_request() {
    let host = host();
    let result = host
        .call_command(
            "command.jobs.run",
            serde_json::json!({ "session_id": "s1", "args": ["kill", "job_ab12cd"] }),
        )
        .expect("call /jobs kill");
    let CommandResult::Ipc(value) = result else {
        panic!("expected an IPC result, got {result:?}");
    };
    let request =
        serde_json::from_value::<rb_ipc::ClientRequest>(value).expect("decodes as ClientRequest");
    assert!(matches!(
        request,
        rb_ipc::ClientRequest::KillJob { session_id, job_id }
            if session_id == "s1" && job_id == "job_ab12cd"
    ));
}

fn shell_result(output: &str) -> String {
    let host = host();
    let node = host
        .call_renderer(
            "renderer.content.tool_result.render",
            serde_json::json!({
                "type": "tool_result",
                "tool_use_id": "c",
                "tool_name": "shell",
                "output": output,
                "is_error": false
            }),
            serde_json::json!({}),
        )
        .expect("tool result renders");
    texts(&node)
}

#[test]
fn a_shell_result_with_a_job_note_shows_the_output_then_the_note() {
    let text = shell_result(
        "status: 0\nstdout:\nlaunched\n\nstderr:\n<empty>\n\n@@job@@\n\
         The command exited, but processes it started are still running. They continue as \
         background job job_ab12cd (log: /x.log).",
    );
    assert!(text.contains("launched"), "{text}");
    assert!(text.contains("background job job_ab12cd"), "{text}");
    assert!(
        !text.contains("@@job@@"),
        "the marker is not shown:\n{text}"
    );
    assert!(
        !text.contains("<empty>"),
        "empty stderr stays hidden:\n{text}"
    );
    assert!(!text.contains("exit 0"), "{text}");
}

#[test]
fn an_ordinary_shell_result_renders_as_before() {
    let text = shell_result("status: 3\nstdout:\nout\n\nstderr:\nbad");
    assert!(text.contains("exit 3"), "{text}");
    assert!(text.contains("out"), "{text}");
    assert!(text.contains("bad"), "{text}");
}

#[test]
fn a_shell_call_header_names_the_directory_the_model_chose() {
    let host = host();
    // Cards are cached by call id, so each render uses its own.
    let render = |id: &str, input: serde_json::Value, open: bool| {
        let node = host
            .call_panel_render(
                &transcript_renderer_id(&host),
                serde_json::json!({
                    "panel_id": "transcript",
                    "area": { "width": 80, "height": 24 },
                    "scroll_offset": 0,
                    "mode": "normal",
                    "folds": { id: open },
                    "state": { "transcript": {
                        "messages": [{ "id": format!("a-{id}"), "role": "Assistant", "content": [
                            { "type": "tool_use", "id": id, "name": "shell", "input": input }
                        ], "created_at": 1 }],
                        "streaming": { "text": "", "thinking": "", "tool_uses": [], "waiting": false }
                    } }
                }),
            )
            .expect("panel render ok");
        texts(&node)
    };
    let named = render(
        "c1",
        serde_json::json!({ "command": "make all", "workdir": "crates/rustbucket" }),
        true,
    );
    assert!(named.replace('\n', "").contains("make all"), "{named}");
    assert!(named.contains("Directory: crates/rustbucket"), "{named}");
    let closed = render(
        "c3",
        serde_json::json!({ "command": "make all", "workdir": "crates/rustbucket" }),
        false,
    );
    assert!(!closed.contains("Directory:"), "{closed}");
    let plain = render("c2", serde_json::json!({ "command": "make all" }), true);
    assert!(!plain.contains("Directory:"), "{plain}");
}
