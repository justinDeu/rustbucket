//! The Lua kit through the real binary: `require` from the config
//! directory's `lua/` folder, the core namespaces, and `null` in a hook
//! context.

use crate::harness::{Env, Script};
use serde_json::{Value, json};

const OK: Option<i32> = Some(0);

fn tool_text(request: &Value) -> String {
    request["messages"]
        .as_array()
        .and_then(|messages| messages.iter().find(|m| m["role"] == "tool"))
        .and_then(|m| m["content"].as_str())
        .unwrap_or_default()
        .to_string()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_module_under_the_config_lua_folder_reaches_a_hook_that_sees_null_as_the_sentinel() {
    let script = Script::new()
        .tool(
            "call_1",
            "shell",
            json!({"command": "touch ran.marker", "note": null}),
        )
        .text("done");
    let env = Env::new(script).await;
    std::fs::create_dir_all(env.config_dir.join("lua")).expect("lua dir");
    std::fs::write(
        env.config_dir.join("lua/guard.lua"),
        r#"
        local M = {}
        function M.check(ctx)
          if ctx.input.note == rb.json.null then
            return { deny = "the null survived: " .. rb.json.encode(ctx.input.note) }
          end
        end
        return M
        "#,
    )
    .expect("write guard.lua");
    env.append_init_lua(
        r#"
        assert(rb.api_level == 1)
        rb.on("tool.call", require("guard").check)
        "#,
    );

    let out = env
        .rb(&["run", "--permission-mode", "allow", "make the marker"])
        .await;

    assert_eq!(out.code, OK, "stderr: {}", out.stderr);
    assert!(
        !env.work_dir.join("ran.marker").exists(),
        "the hook saw the null and denied the call"
    );
    let requests = env.server.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(tool_text(&requests[1]), "the null survived: null");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_flat_module_in_the_config_directory_still_resolves() {
    let script = Script::new()
        .tool("call_1", "shell", json!({"command": "touch ran.marker"}))
        .text("done");
    let env = Env::new(script).await;
    std::fs::write(
        env.config_dir.join("flatguard.lua"),
        r#"return { check = function() return { deny = "flat module" } end }"#,
    )
    .expect("write flatguard.lua");
    env.append_init_lua(r#"rb.on("tool.call", require("flatguard").check)"#);

    let out = env
        .rb(&["run", "--permission-mode", "allow", "make the marker"])
        .await;

    assert_eq!(out.code, OK, "stderr: {}", out.stderr);
    let requests = env.server.requests();
    assert_eq!(tool_text(&requests[1]), "flat module");
}
