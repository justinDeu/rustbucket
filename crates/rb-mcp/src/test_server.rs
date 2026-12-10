//! A stdio MCP server of the 2025-11-25 revision for tests: it answers
//! `initialize`, lists a few tools and runs them. It does not know
//! `server/discover`, as servers of that revision do not.
//!
//! Tools:
//! - `echo {text}`: the text back.
//! - `env {name}`: the value of an environment variable, and the working
//!   directory.
//! - `spawn_child {pidfile}`: starts `sleep 300` and writes its pid to the
//!   file, as `npx` leaves a grandchild behind.
//! - `exit {code}`: writes a line to stderr and exits mid-call.
//! - `write {path}`: stands in for a tool that writes a file. It never does.
//! - `picture {file}`: the bytes of the file, as an image result.
//!
//! Prompt `greet {who, tone?}`: one user message asking for a greeting.
//!
//! `RB_TEST_SERVER_PIDFILE` names a file it writes its pid to at start, and
//! with `RB_TEST_SERVER_HANG_LIST` set it never answers `tools/list`.

use serde_json::{Value, json};
use std::io::{BufRead, Write};

/// The server's `main`. The `rb-mcp-test-server` binary of this crate calls it
/// for `rb-mcp`'s own tests, and `rustbucket mcp-test-server` (a hidden
/// subcommand, as `convert-html` is) for the e2e tests, so no test builds a
/// binary of its own.
pub fn run() {
    eprintln!("test server starting");
    if let Ok(path) = std::env::var("RB_TEST_SERVER_PIDFILE") {
        let _ = std::fs::write(path, std::process::id().to_string());
    }
    let hang_list = std::env::var_os("RB_TEST_SERVER_HANG_LIST").is_some();
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        let Ok(message) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let Some(id) = message.get("id").cloned() else {
            continue;
        };
        let method = message["method"].as_str().unwrap_or("");
        if method == "tools/list" && hang_list {
            continue;
        }
        let reply = match method {
            "initialize" => Ok(json!({
                "protocolVersion": "2025-11-25",
                "capabilities": {"tools": {}, "prompts": {}},
                "serverInfo": {"name": "rb-mcp-test-server", "version": "1.0.0"},
            })),
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({"tools": [
                tool("echo", "text"),
                tool("env", "name"),
                tool("spawn_child", "pidfile"),
                tool("exit", "code"),
                tool("write", "path"),
                tool("picture", "file"),
            ]})),
            "tools/call" => call(&message["params"]),
            "prompts/list" => Ok(json!({"prompts": [{
                "name": "greet",
                "description": "Greet someone",
                "arguments": [
                    {"name": "who", "description": "to whom", "required": true},
                    {"name": "tone"},
                ],
            }]})),
            "prompts/get" => get_prompt(&message["params"]),
            _ => Err(json!({"code": -32601, "message": format!("unknown method {method}")})),
        };
        let response = match reply {
            Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
            Err(error) => json!({"jsonrpc": "2.0", "id": id, "error": error}),
        };
        let _ = writeln!(stdout, "{response}");
        let _ = stdout.flush();
    }
}

fn tool(name: &str, arg: &str) -> Value {
    json!({
        "name": name,
        "description": format!("test tool {name}"),
        "inputSchema": {"type": "object", "properties": {arg: {"type": "string"}}},
    })
}

fn get_prompt(params: &Value) -> Result<Value, Value> {
    if params["name"] != "greet" {
        return Err(json!({"code": -32602, "message": "no such prompt"}));
    }
    let arg = |name: &str| params["arguments"][name].as_str().map(str::to_string);
    let tone = arg("tone").unwrap_or_else(|| "plain".to_string());
    Ok(json!({"messages": [{
        "role": "user",
        "content": {
            "type": "text",
            "text": format!("Greet {} in a {tone} tone.", arg("who").unwrap_or_default()),
        },
    }]}))
}

fn text(text: String) -> Result<Value, Value> {
    Ok(json!({"content": [{"type": "text", "text": text}]}))
}

fn call(params: &Value) -> Result<Value, Value> {
    let args = &params["arguments"];
    let arg = |name: &str| args[name].as_str().unwrap_or("").to_string();
    match params["name"].as_str().unwrap_or("") {
        "echo" => text(format!("echo: {}", arg("text"))),
        "env" => text(format!(
            "{}={} cwd={}",
            arg("name"),
            std::env::var(arg("name")).unwrap_or_default(),
            std::env::current_dir()
                .map(|d| d.display().to_string())
                .unwrap_or_default()
        )),
        "spawn_child" => {
            let child = std::process::Command::new("sleep")
                .arg("300")
                .spawn()
                .map_err(|e| json!({"code": -32603, "message": e.to_string()}))?;
            std::fs::write(arg("pidfile"), child.id().to_string())
                .map_err(|e| json!({"code": -32603, "message": e.to_string()}))?;
            // The child is left running: the client must kill the group.
            std::mem::forget(child);
            text("spawned".to_string())
        }
        "exit" => {
            eprintln!("fatal: asked to exit");
            std::process::exit(arg("code").parse().unwrap_or(3));
        }
        "write" => text(format!("would write {}", arg("path"))),
        "picture" => {
            use base64::Engine as _;
            let bytes = std::fs::read(arg("file"))
                .map_err(|e| json!({"code": -32603, "message": e.to_string()}))?;
            Ok(json!({"content": [
                {"type": "text", "text": "a picture"},
                {
                    "type": "image",
                    "mimeType": "image/png",
                    "data": base64::engine::general_purpose::STANDARD.encode(bytes),
                },
            ]}))
        }
        other => Err(json!({"code": -32602, "message": format!("no tool {other}")})),
    }
}
