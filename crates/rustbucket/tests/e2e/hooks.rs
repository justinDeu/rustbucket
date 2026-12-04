//! Command hooks, registered by `init.lua` with `rb.hooks.register_command`,
//! through the real binary: the program gets the event as JSON, and what it
//! prints decides.

use crate::harness::{Env, Script};
use serde_json::{Value, json};

const OK: Option<i32> = Some(0);

/// Register each of `hooks` in `init.lua`.
fn configure(env: &Env, hooks: Value) {
    for hook in hooks.as_array().expect("a list of hooks") {
        env.append_user_init(&format!(
            "rb.hooks.register_command({})",
            rb_engine::config::lua_value::lua_source(hook)
        ));
    }
}

fn marker_script() -> Script {
    Script::new()
        .tool("call_1", "shell", json!({"command": "touch ran.marker"}))
        .text("done")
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_command_hook_that_prints_deny_vetoes_a_shell_call() {
    let env = Env::new(marker_script()).await;
    configure(
        &env,
        json!([{
            "id": "no-shell",
            "event": "tool.call",
            "match": {"tool": "shell"},
            "command": ["sh", "-c", "cat > /dev/null; echo '{\"deny\": \"no\"}'"],
        }]),
    );

    let out = env
        .rb(&["run", "--permission-mode", "allow", "make the marker"])
        .await;

    assert_eq!(out.code, OK, "stderr: {}", out.stderr);
    assert!(
        !env.work_dir.join("ran.marker").exists(),
        "the hook vetoed the call, so it never ran"
    );
    let requests = env.server.requests();
    assert_eq!(requests.len(), 2, "the model was told and answered");
    assert_eq!(tool_text(&requests[1]), "no");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hook_that_prints_nothing_changes_nothing() {
    let env = Env::new(marker_script()).await;
    configure(
        &env,
        json!([{
            "event": "tool.call",
            "command": ["sh", "-c", "cat > /dev/null"],
        }]),
    );

    let out = env
        .rb(&["run", "--permission-mode", "allow", "make the marker"])
        .await;

    assert_eq!(out.code, OK, "stderr: {}", out.stderr);
    assert!(env.work_dir.join("ran.marker").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failing_hook_fails_open_and_a_failing_guard_fails_closed() {
    // An ordinary hook that exits non-zero is ignored.
    let env = Env::new(marker_script()).await;
    configure(
        &env,
        json!([{"event": "tool.call", "command": ["sh", "-c", "exit 3"]}]),
    );
    let out = env
        .rb(&["run", "--permission-mode", "allow", "make the marker"])
        .await;
    assert_eq!(out.code, OK, "stderr: {}", out.stderr);
    assert!(env.work_dir.join("ran.marker").exists(), "it failed open");

    // The same hook as a guard denies the call.
    let env = Env::new(marker_script()).await;
    configure(
        &env,
        json!([{"event": "tool.call", "guard": true,
                "command": ["sh", "-c", "echo broken >&2; exit 3"]}]),
    );
    let out = env
        .rb(&["run", "--permission-mode", "allow", "make the marker"])
        .await;
    assert_eq!(out.code, OK, "stderr: {}", out.stderr);
    assert!(
        !env.work_dir.join("ran.marker").exists(),
        "it failed closed"
    );
    let told = tool_text(&env.server.requests()[1]);
    assert!(told.contains("failed") && told.contains("broken"), "{told}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hook_that_runs_past_its_timeout_is_killed() {
    let env = Env::new(marker_script()).await;
    configure(
        &env,
        json!([{"event": "tool.call", "guard": true, "timeout_ms": 200,
                "command": ["sh", "-c", "sleep 30"]}]),
    );

    let out = env
        .rb(&["run", "--permission-mode", "allow", "make the marker"])
        .await;

    assert_eq!(out.code, OK, "stderr: {}", out.stderr);
    assert!(!env.work_dir.join("ran.marker").exists());
    assert!(tool_text(&env.server.requests()[1]).contains("timed out"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hook_reads_the_event_as_json_in_the_session_directory() {
    let env = Env::new(marker_script()).await;
    let seen = env.data_dir.join("seen.jsonl");
    let log = seen.to_string_lossy().to_string();
    configure(
        &env,
        json!([{
            "event": "tool.result",
            "command": ["sh", "-c", format!("cat >> {log}; echo >> {log}; pwd >> {log}")],
        }]),
    );

    let out = env
        .rb(&["run", "--permission-mode", "allow", "make the marker"])
        .await;

    assert_eq!(out.code, OK, "stderr: {}", out.stderr);
    let text = std::fs::read_to_string(&seen).expect("the hook ran");
    let mut lines = text.lines();
    let ctx: Value = serde_json::from_str(lines.next().unwrap()).expect("one JSON object");
    assert_eq!(ctx["event"], "tool.result");
    assert_eq!(ctx["tool"], "shell");
    assert_eq!(ctx["tool_use_id"], "call_1");
    assert_eq!(ctx["input"]["command"], "touch ran.marker");
    assert_eq!(ctx["is_error"], false);
    assert_eq!(ctx["mode"], "allow");
    assert_eq!(ctx["command"]["program"], "touch");
    assert_eq!(
        std::fs::canonicalize(lines.next().unwrap()).unwrap(),
        std::fs::canonicalize(&env.work_dir).unwrap(),
        "the hook runs in the session's directory"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_turn_complete_hook_can_ask_for_another_round() {
    let env = Env::new(Script::new().text("first").text("second")).await;
    let flag = env.data_dir.join("asked");
    let flag = flag.to_string_lossy().to_string();
    configure(
        &env,
        json!([{
            "event": "turn.complete",
            // Asks once, then lets the turn end.
            "command": ["sh", "-c", format!(
                "cat > /dev/null; if [ ! -e {flag} ]; then touch {flag}; \
                 echo '{{\"continue\": \"run the tests\"}}'; fi"
            )],
        }]),
    );

    let out = env
        .rb(&["run", "--output-format", "json", "say something"])
        .await;

    assert_eq!(out.code, OK, "stderr: {}", out.stderr);
    let requests = env.server.requests();
    assert_eq!(requests.len(), 2, "the hook kept the turn going once");
    let last_user = requests[1]["messages"]
        .as_array()
        .and_then(|m| m.iter().rev().find(|m| m["role"] == "user"))
        .and_then(|m| m["content"].as_str())
        .unwrap_or_default()
        .to_string();
    // The text reaches the model as a note of the harness, not as the
    // user's words.
    assert_eq!(
        last_user,
        "<reminder source=\"core\" kind=\"continue\">\nrun the tests\n</reminder>"
    );
    assert_eq!(out.json()["result"], "second");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_prompt_submit_hook_can_block_the_prompt() {
    let env = Env::new(Script::new().text("never asked")).await;
    configure(
        &env,
        json!([{
            "event": "prompt.submit",
            "command": ["sh", "-c", "cat > /dev/null; echo '{\"block\": \"not now\"}'"],
        }]),
    );

    let out = env.rb(&["run", "--output-format", "json", "hello"]).await;

    eprintln!("OUT {out:?}");
    assert_eq!(env.server.request_count(), 0, "the model was not asked");
    assert!(
        out.code != OK || out.json()["result"] != "never asked",
        "{out:?}"
    );
}
