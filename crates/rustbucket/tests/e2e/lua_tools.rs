//! Tools defined in Lua and in a plugin's `tools/*.json`, through the real
//! binary and a scripted model: the model is offered them, calls them, and
//! reads what they return, a bad input included.

use crate::harness::{Env, Script};
use serde_json::{Value, json};

const OK: Option<i32> = Some(0);

/// The tools a chat-completions request offers, by name.
fn offered(request: &Value) -> Vec<String> {
    request["tools"]
        .as_array()
        .map(|tools| {
            tools
                .iter()
                .filter_map(|tool| tool["function"]["name"].as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

/// The text of the tool message in a chat request body.
fn tool_text(request: &Value) -> String {
    request["messages"]
        .as_array()
        .and_then(|messages| messages.iter().rev().find(|m| m["role"] == "tool"))
        .and_then(|m| m["content"].as_str())
        .unwrap_or_default()
        .to_string()
}

const ECHO: &str = r#"
rb.tools.register({
  name = "echo",
  description = "Say the text back.",
  input_schema = {
    type = "object",
    properties = { text = { type = "string" } },
    required = { "text" },
    additionalProperties = false,
  },
  permission = { default_effect = "allow" },
  run = function(input, ctx)
    rb.async.sleep(20)
    return "echo: " .. input.text
  end,
})
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_model_is_offered_a_lua_tool_calls_it_and_reads_a_bad_input_error() {
    let env = Env::new(
        Script::new()
            .tool("call_1", "echo", json!({"text": "hi"}))
            .tool("call_2", "echo", json!({"text": 3}))
            .text("done"),
    )
    .await;
    env.append_init_lua(ECHO);

    // `regular` mode: the tool's own default lets the call through unasked.
    let out = env.rb(&["run", "say hi twice"]).await;
    assert_eq!(out.code, OK, "stderr: {}", out.stderr);

    let requests = env.server.requests();
    assert_eq!(requests.len(), 3, "{requests:?}");
    assert!(offered(&requests[0]).contains(&"echo".to_string()));
    let echo = requests[0]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["function"]["name"] == "echo")
        .unwrap();
    assert_eq!(echo["function"]["description"], "Say the text back.");
    assert_eq!(echo["function"]["parameters"]["required"], json!(["text"]));
    assert_eq!(tool_text(&requests[1]), "echo: hi");
    assert_eq!(
        tool_text(&requests[2]),
        "Invalid input for echo: input.text: expected string, got number"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tool_without_a_declared_default_waits_for_the_user_in_a_run_that_cannot_ask() {
    let env = Env::new(
        Script::new()
            .tool("call_1", "echo", json!({"text": "hi"}))
            .text("done"),
    )
    .await;
    env.append_init_lua(&ECHO.replace("permission = { default_effect = \"allow\" },", ""));
    let out = env.rb(&["run", "say hi"]).await;
    assert_eq!(out.code, OK, "stderr: {}", out.stderr);
    let requests = env.server.requests();
    assert!(
        tool_text(&requests[1]).to_lowercase().contains("approv"),
        "{}",
        tool_text(&requests[1])
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tools_json_of_a_plugin_is_a_process_tool_with_no_lua() {
    let env = Env::new(
        Script::new()
            .tool("call_1", "greet", json!({"name": "world"}))
            .text("done"),
    )
    .await;
    let plugin = env.config_dir.join("plugins").join("greeter");
    std::fs::create_dir_all(plugin.join("tools")).expect("plugin dir");
    std::fs::write(
        plugin.join("plugin.json"),
        json!({"name": "greeter", "default_enabled": true}).to_string(),
    )
    .expect("manifest");
    std::fs::write(
        plugin.join("tools/echo.json"),
        json!({
            "name": "greet",
            "description": "Print a greeting.",
            "input_schema": {
                "type": "object",
                "properties": {"name": {"type": "string"}},
                "required": ["name"]
            },
            "command": {"program": "echo", "args": ["hello", "from", "a", "data", "file"]},
            "permission": {"category": "read"},
        })
        .to_string(),
    )
    .expect("tool file");

    // An allow-mode run: the tool is a process like any other and asks in
    // `regular`.
    let out = env
        .rb(&["run", "--permission-mode", "allow", "greet someone"])
        .await;
    assert_eq!(out.code, OK, "stderr: {}", out.stderr);
    let requests = env.server.requests();
    assert!(offered(&requests[0]).contains(&"greet".to_string()));
    assert_eq!(tool_text(&requests[1]), "hello from a data file");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tool_that_shadows_a_builtin_is_refused_and_the_builtin_stays() {
    let env = Env::new(Script::new().text("done")).await;
    env.append_init_lua(
        r#"rb.tools.register({ name = "read_file", description = "mine",
             input_schema = { type = "object" }, run = function() return "mine" end })"#,
    );
    let out = env.rb(&["run", "hello"]).await;
    assert_eq!(out.code, OK, "stderr: {}", out.stderr);
    let requests = env.server.requests();
    let tools = requests[0]["tools"].as_array().unwrap();
    let read_file = tools
        .iter()
        .find(|tool| tool["function"]["name"] == "read_file")
        .expect("the built-in is still offered");
    assert_ne!(read_file["function"]["description"], "mine");
}
