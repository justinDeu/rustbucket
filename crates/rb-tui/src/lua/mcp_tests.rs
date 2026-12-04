//! Lua-side tests for MCP: the `/mcp` command, its status line note and the
//! resource mention card.

use super::*;
use rb_ipc::{ClientRequest, McpAction};

fn host() -> UiLuaHost {
    let host = UiLuaHost::new().expect("UiLuaHost::new ok");
    host.load_stdlib().expect("load_stdlib ok");
    host
}

fn run(host: &UiLuaHost, args: serde_json::Value, state: serde_json::Value) -> CommandResult {
    host.call_command(
        "command.mcp.run",
        serde_json::json!({ "session_id": "s1", "args": args, "state": state }),
    )
    .expect("call /mcp")
}

fn request(result: CommandResult) -> ClientRequest {
    let CommandResult::Ipc(value) = result else {
        panic!("expected an IPC result, got {result:?}");
    };
    serde_json::from_value(value).expect("decodes as ClientRequest")
}

#[test]
fn bare_mcp_opens_the_view_and_asks_for_the_list() {
    let host = host();
    let sent = request(run(&host, serde_json::json!([]), serde_json::json!({})));
    assert!(
        matches!(sent, ClientRequest::McpStatus { ref session_id } if session_id == "s1"),
        "{sent:?}"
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
fn an_action_and_a_server_send_a_typed_request() {
    let host = host();
    let sent = request(run(
        &host,
        serde_json::json!(["approve", "db"]),
        serde_json::json!({}),
    ));
    assert!(
        matches!(
            sent,
            ClientRequest::McpServerAction { ref server, action: McpAction::Approve, .. } if server == "db"
        ),
        "{sent:?}"
    );
}

/// An MCP prompt is a command of the daemon now (`/server:prompt args`), so
/// `/mcp` has no `prompt` action: it opens the view, as for any word it does
/// not know.
#[test]
fn mcp_has_no_prompt_action() {
    let host = host();
    let sent = request(run(
        &host,
        serde_json::json!(["prompt", "gh", "review"]),
        serde_json::json!({}),
    ));
    assert!(matches!(sent, ClientRequest::McpStatus { .. }), "{sent:?}");
}

#[test]
fn the_status_line_names_servers_that_need_the_user() {
    let host = host();
    let segment = |servers: serde_json::Value| {
        host.call_statusline_segment(
            "statusline.segment.mcp.render",
            serde_json::json!({ "mcp": { "servers": servers } }),
        )
    };
    let failed = segment(
        serde_json::json!([{"name": "a", "state": "failed"}, {"name": "b", "state": "ready"}]),
    )
    .expect("segment");
    assert_eq!(failed.text, "mcp: 1 failed");
    let waiting =
        segment(serde_json::json!([{"name": "a", "state": "needs_approval"}])).expect("segment");
    assert_eq!(waiting.text, "mcp: 1 waiting");
    let fine = segment(serde_json::json!([{"name": "a", "state": "ready"}]));
    assert!(fine.is_err() || fine.unwrap().text.is_empty());
}

#[test]
fn a_resource_mention_card_names_server_and_uri() {
    let host = host();
    let node = host
        .call_renderer(
            "renderer.content.resource_mention.render",
            serde_json::json!({
                "type": "resource_mention", "server": "docs", "uri": "docs://intro",
                "mime_type": "text/markdown", "content": "# Intro", "truncated": true
            }),
            serde_json::json!({}),
        )
        .expect("renders");
    let text = serde_json::to_string(&node).unwrap();
    assert!(text.contains("docs:docs://intro"), "{text}");
    assert!(text.contains("text/markdown, truncated"), "{text}");
}

#[test]
fn an_mcp_tool_is_labelled_by_server_and_tool() {
    let host = host();
    let label: String = host
        .lua
        .load(r#"return rb.ui.tool_label("mcp__github__create_issue")"#)
        .eval()
        .expect("label");
    assert_eq!(label, "github · create_issue");
    let label: String = host
        .lua
        .load(r#"return rb.ui.tool_label("job_output")"#)
        .eval()
        .expect("label");
    assert_eq!(label, "Job Output");
}
