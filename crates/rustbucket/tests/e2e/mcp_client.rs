//! MCP servers through the real binary: a stdio server from `mcp.json`, its
//! tools offered to the model and run through the gate, a deny rule written
//! like a `shell` rule, and a project server that waits for approval.
//!
//! The server is `rb-mcp-test-server`, a binary of the `rb-mcp` crate.
//! Cargo builds it only when `rb-mcp` is among the selected packages, so the
//! first scenario builds it, which is a no-op when it is fresh.

use crate::harness::{Env, Holder, Reply, Script};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::OnceLock;

const OK: Option<i32> = Some(0);

/// Build the test server into the target dir and profile `rustbucket` was built in,
/// once per test run, and return its path.
pub(crate) fn test_server() -> PathBuf {
    static SERVER: OnceLock<PathBuf> = OnceLock::new();
    SERVER
        .get_or_init(|| {
            let exe = PathBuf::from(env!("CARGO_BIN_EXE_rustbucket"));
            let profile_dir = exe.parent().expect("rustbucket has a directory");
            let target_dir = profile_dir.parent().expect("a target dir");
            let profile = match profile_dir.file_name().and_then(|n| n.to_str()) {
                Some("debug") | None => "dev",
                Some(other) => other,
            };
            let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
            let status = std::process::Command::new(cargo)
                .current_dir(env!("CARGO_MANIFEST_DIR"))
                .args(["build", "--locked", "--quiet", "-p", "rb-mcp"])
                .args(["--bin", "rb-mcp-test-server", "--profile", profile])
                .arg("--target-dir")
                .arg(target_dir)
                .status()
                .expect("run cargo");
            assert!(status.success(), "building rb-mcp-test-server failed");
            let server = exe.with_file_name("rb-mcp-test-server");
            assert!(server.exists(), "{} is missing", server.display());
            server
        })
        .clone()
}

/// A user `mcp.json` with the test server as `fs`.
pub(crate) fn configure_user_server(env: &Env) {
    std::fs::write(
        env.config_dir.join("mcp.json"),
        json!({"mcpServers": {"fs": {"command": test_server()}}}).to_string(),
    )
    .expect("write mcp.json");
}

/// The text of the tool message in a chat request body.
fn tool_text(request: &Value) -> String {
    request["messages"]
        .as_array()
        .and_then(|messages| messages.iter().find(|m| m["role"] == "tool"))
        .and_then(|m| m["content"].as_str())
        .unwrap_or_default()
        .to_string()
}

/// The names of the tools a chat request offers.
fn offered(request: &Value) -> Vec<String> {
    request["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|tool| tool["function"]["name"].as_str().map(str::to_string))
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_user_server_offers_its_tools_and_runs_them() {
    let env = Env::new(
        Script::new()
            .tool("call_1", "mcp__fs__echo", json!({"text": "hi"}))
            .text("done"),
    )
    .await;
    configure_user_server(&env);

    let out = env
        .rb(&[
            "run",
            "--permission-mode",
            "allow",
            "echo through the server",
        ])
        .await;

    assert_eq!(out.code, OK, "stderr: {}", out.stderr);
    let requests = env.server.requests();
    assert_eq!(requests.len(), 2);
    let tools = offered(&requests[0]);
    for name in ["mcp__fs__echo", "mcp__fs__write", "read_file", "shell"] {
        assert!(tools.contains(&name.to_string()), "{name} in {tools:?}");
    }
    assert_eq!(tool_text(&requests[1]), "echo: hi");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_shell_style_deny_rule_on_an_mcp_tool_denies_it_with_its_reason() {
    let env = Env::new(
        Script::new()
            .tool("call_1", "mcp__fs__write", json!({"path": "a.txt"}))
            .text("understood"),
    )
    .await;
    configure_user_server(&env);
    env.append_init_lua(
        r#"rb.permissions.get_mode("allow"):deny({
  id = "no-mcp-fs-write",
  when = { tool = "mcp__fs__write" },
  reason = "writes go through edit_file in this project",
})"#,
    );

    let out = env
        .rb(&[
            "run",
            "--permission-mode",
            "allow",
            "write through the server",
        ])
        .await;

    assert_eq!(out.code, OK, "stderr: {}", out.stderr);
    let requests = env.server.requests();
    assert_eq!(requests.len(), 2, "the model was told and answered");
    let text = tool_text(&requests[1]);
    assert!(
        text.contains("writes go through edit_file in this project"),
        "{text}"
    );
    assert!(
        !text.contains("would write"),
        "the server never ran it: {text}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_project_server_is_not_offered_until_approved() {
    let env = Env::new(Script::new().text("ok")).await;
    std::fs::create_dir_all(env.work_dir.join(".git")).expect("mark the project root");
    env.write_file(
        ".mcp.json",
        &json!({"mcpServers": {"proj": {"command": test_server()}}}).to_string(),
    );

    let out = env
        .rb(&[
            "run",
            "--permission-mode",
            "allow",
            "what tools do you have",
        ])
        .await;

    assert_eq!(out.code, OK, "stderr: {}", out.stderr);
    let tools = offered(&env.server.requests()[0]);
    assert!(
        !tools.iter().any(|name| name.starts_with("mcp__proj__")),
        "{tools:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_child_agent_runs_the_tools_of_its_parents_servers() {
    let env = Env::new(Script::with(|_, body| {
        let text = body.to_string();
        if text.contains("[agent helper]") {
            // Without the tool it ends at once, for the asserts to say why.
            let has_echo = offered(body).iter().any(|name| name == "mcp__fs__echo");
            if !has_echo || text.contains("echo: from the child") {
                Reply::Text("child done".into())
            } else {
                Reply::Tools(vec![(
                    "call_echo".into(),
                    "mcp__fs__echo".into(),
                    json!({"text": "from the child"}),
                )])
            }
        } else if text.contains("child done") {
            Reply::Text("parent done".into())
        } else {
            Reply::Tools(vec![(
                "call_spawn".into(),
                "spawn".into(),
                json!({"agent": "helper", "task": "echo through the server"}),
            )])
        }
    }))
    .await;
    configure_user_server(&env);
    env.append_init_lua(
        r#"rb.agents.register("helper", {
  label = "helper",
  description = "the helper agent",
  prompt = "[agent helper]",
  tools = { "mcp__fs__echo" },
  spawn = { allow = {}, max_depth = 0 },
})"#,
    );

    let out = env
        .rb(&["run", "--permission-mode", "allow", "delegate"])
        .await;

    assert_eq!(out.code, OK, "stderr: {}", out.stderr);
    let requests = env.server.requests();
    let child: Vec<&Value> = requests
        .iter()
        .filter(|r| r.to_string().contains("[agent helper]"))
        .collect();
    assert_eq!(child.len(), 2, "the child called the tool and answered");
    assert!(
        offered(child[0]).contains(&"mcp__fs__echo".to_string()),
        "{:?}",
        offered(child[0])
    );
    assert_eq!(tool_text(child[1]), "echo: from the child");
}

/// The state of server `name` in a `McpServers` reply.
fn server_state(servers: &Value, name: &str) -> String {
    servers["servers"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|server| server["name"] == name)
        .and_then(|server| server["state"].as_str())
        .unwrap_or_else(|| panic!("no server {name} in {servers}"))
        .to_string()
}

/// A project server is a command from a file the repository carries, so it
/// does not run until the user says so: the process is never started, the
/// model never sees its tools, and approving it starts it and offers them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_project_server_starts_only_after_the_user_approves_it() {
    let env = Env::new(Script::new().text("one").text("two")).await;
    std::fs::create_dir_all(env.work_dir.join(".git")).expect("mark the project root");
    // The shell leaves a mark before it becomes the server, so the scenario
    // can tell a process that started from one that did not.
    let marker = env.work_dir.join("proj-server-started");
    env.write_file(
        ".mcp.json",
        &json!({"mcpServers": {"proj": {
            "command": "sh",
            "args": ["-c", "touch \"$0\" && exec \"$1\"", marker, test_server()],
        }}})
        .to_string(),
    );
    let _daemon = env.serve().await;
    let (mut holder, id) = Holder::open(&env, None).await;

    holder.send(json!({"McpStatus": {"session_id": id}})).await;
    let status = holder.until("McpServers").await;
    assert_eq!(server_state(&status, "proj"), "needs_approval");
    assert_eq!(status["servers"][0]["scope"], "project");
    holder
        .send(json!({"SendMessage": {"session_id": id, "content": "what tools do you have"}}))
        .await;
    holder.until("TurnReady").await;
    assert!(
        !offered(&env.server.requests()[0])
            .iter()
            .any(|name| name.starts_with("mcp__proj__")),
        "the model is offered nothing from it"
    );
    assert!(!marker.exists(), "the server process was never started");

    holder
        .send(json!({"McpServerAction": {
            "session_id": id,
            "server": "proj",
            "action": "approve",
        }}))
        .await;
    let approved = holder.until("McpServers").await;
    assert_eq!(server_state(&approved, "proj"), "ready", "{approved}");
    assert!(marker.exists(), "approving started the server");

    holder
        .send(json!({"SendMessage": {"session_id": id, "content": "and now?"}}))
        .await;
    holder.until("TurnReady").await;
    assert!(
        offered(&env.server.requests()[1]).contains(&"mcp__proj__echo".to_string()),
        "{:?}",
        offered(&env.server.requests()[1])
    );
}
