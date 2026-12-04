//! The host API of `rustbucket` through the real binary and a scripted model: a
//! plugin uses what its manifest declares and is refused the rest, a script's
//! spawn backend runs a child the model asked for, and a script's exec
//! wrapper rewrites the shell tool's command.

use crate::harness::{Env, Script};
use serde_json::{Value, json};

const OK: Option<i32> = Some(0);

/// The text of the last tool message in a chat request body.
fn tool_text(request: &Value) -> String {
    request["messages"]
        .as_array()
        .and_then(|messages| messages.iter().rev().find(|m| m["role"] == "tool"))
        .and_then(|m| m["content"].as_str())
        .unwrap_or_default()
        .to_string()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plugin_uses_what_it_declared_and_is_refused_the_rest() {
    let env = Env::new(
        Script::new()
            .tool("call_1", "demo", json!({}))
            .tool("call_2", "demo", json!({}))
            .text("done"),
    )
    .await;
    let plugin = env.config_dir.join("plugins").join("hostdemo");
    std::fs::create_dir_all(plugin.join("plugin")).expect("plugin dir");
    std::fs::write(
        plugin.join("plugin.json"),
        json!({
            "name": "hostdemo",
            "default_enabled": true,
            "capabilities": {
                "fs": { "read": ["$data"], "write": ["$data"] },
                "process": ["echo"],
            },
        })
        .to_string(),
    )
    .expect("manifest");
    std::fs::write(
        plugin.join("plugin/demo.lua"),
        r#"
rb.tools.register({
  name = "demo",
  description = "Uses the host API.",
  input_schema = { type = "object" },
  run = function()
    local dir = rb.plugin.data_dir()
    rb.fs.write(dir .. "/note.txt", "hello")
    local count = (rb.store.get("count") or 0) + 1
    rb.store.set("count", count)
    local echo = rb.process.run({ cmd = "echo", args = { "from", "echo" } })
    local outside = pcall(rb.fs.read, "/etc/hostname")
    local shell = pcall(rb.process.run, { cmd = "sh", args = { "-c", "true" } })
    return table.concat({
      rb.fs.read(dir .. "/note.txt"),
      (echo.stdout:gsub("\n", "")),
      tostring(count),
      "http=" .. tostring(rb.http),
      "outside=" .. tostring(outside),
      "sh=" .. tostring(shell),
    }, "|")
  end,
})
"#,
    )
    .expect("script");
    // The plugin's tool asks in `regular`, and nobody is there to answer.
    let out = env
        .rb(&[
            "run",
            "--permission-mode",
            "allow",
            "use the host api twice",
        ])
        .await;
    assert_eq!(out.code, OK, "stderr: {}", out.stderr);
    let requests = env.server.requests();
    assert_eq!(requests.len(), 3, "{requests:?}");
    assert_eq!(
        tool_text(&requests[1]),
        "hello|from echo|1|http=nil|outside=false|sh=false"
    );
    // The store kept the count between the two calls.
    assert_eq!(
        tool_text(&requests[2]),
        "hello|from echo|2|http=nil|outside=false|sh=false"
    );
    let stored = env.data_dir.join("plugin-data/hostdemo/store.json");
    assert_eq!(
        std::fs::read_to_string(stored).expect("the store file"),
        r#"{"count":2}"#
    );
}

const BACKEND: &str = r#"
rb.agents.register("worker", { description = "does a job", prompt = "work", tools = {} })
rb.spawn.register_backend("proc", {
  start = function(plan, ctx)
    local p = rb.process.spawn({ cmd = "sh", args = { "-c", "echo ran:" .. plan.agent .. ":" .. plan.task } })
    return {
      wait = function()
        local line = p:read_line()
        p:wait()
        return { text = line }
      end,
      cancel = function() p:kill() end,
    }
  end,
})
rb.spawn.set_default("proc")
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lua_spawn_backend_runs_the_child_the_model_asked_for() {
    let env = Env::new(
        Script::new()
            .tool(
                "call_1",
                "spawn",
                json!({ "agent": "worker", "task": "tidy up" }),
            )
            .text("done"),
    )
    .await;
    env.append_init_lua(BACKEND);
    let out = env
        .rb(&["run", "--permission-mode", "allow", "delegate it"])
        .await;
    assert_eq!(out.code, OK, "stderr: {}", out.stderr);
    let requests = env.server.requests();
    assert_eq!(
        requests.len(),
        2,
        "no model request for the child: {requests:?}"
    );
    assert!(
        tool_text(&requests[1]).contains("ran:worker:tidy up"),
        "{}",
        tool_text(&requests[1])
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lua_exec_wrapper_rewrites_the_shell_tools_command() {
    let env = Env::new(
        Script::new()
            .tool(
                "call_1",
                "shell",
                json!({ "command": "echo \"wrapped=$RB_E2E_WRAPPED\"" }),
            )
            .text("done"),
    )
    .await;
    env.append_init_lua(
        r#"rb.exec.register_wrapper("mark", { prefix = { "env", "RB_E2E_WRAPPED=yes" } }, { purposes = { "tool" } })"#,
    );
    let out = env
        .rb(&["run", "--permission-mode", "allow", "say where you run"])
        .await;
    assert_eq!(out.code, OK, "stderr: {}", out.stderr);
    let requests = env.server.requests();
    assert!(
        tool_text(&requests[1]).contains("wrapped=yes"),
        "{}",
        tool_text(&requests[1])
    );
}
