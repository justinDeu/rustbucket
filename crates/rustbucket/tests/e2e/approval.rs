//! Approvals through the socket: a held call, the client's answer, and the
//! hooks around the call that runs.

use crate::harness::{Env, Holder, Script, Wire, per_dialect, result_ids};
use serde_json::{Value, json};
use std::path::Path;

/// `init.lua` lines that log every `tool.call` and `tool.result` firing to
/// `log`, one line each.
fn hook_logger(log: &Path) -> String {
    format!(
        r#"
local function log(line)
  local f = assert(io.open({log:?}, "a"))
  f:write(line, "\n")
  f:close()
end
rb.on("tool.call", function(ctx)
  log("tool.call " .. ctx.tool .. " " .. ctx.tool_use_id)
end)
rb.on("tool.result", function(ctx)
  log("tool.result " .. ctx.tool .. " " .. ctx.tool_use_id .. " " .. (ctx.is_error and "error" or "success"))
end)
"#
    )
}

fn lines(path: &Path) -> Vec<String> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

/// Ask for an approval, answer it, and wait for the turn to end.
async fn approve_one(env: &Env, holder: &mut Holder, id: &str, approved: bool) -> Value {
    holder
        .send(json!({"SendMessage": {"session_id": id, "content": "make the marker"}}))
        .await;
    let asked = holder.until("BatchApprovalRequested").await;
    let items = asked["items"].as_array().expect("items");
    assert_eq!(items.len(), 1, "one held call: {asked}");
    assert_eq!(items[0]["tool_name"], "shell");
    assert_eq!(items[0]["args"]["command"], "touch ran.marker");
    assert!(
        !env.work_dir.join("ran.marker").exists(),
        "a held call must not run before the answer"
    );
    let approval_id = items[0]["approval_id"].as_str().expect("approval id");
    holder
        .send(json!({"BatchApprovalResponse": {
            "session_id": id,
            "decisions": {approval_id: {"approved": approved}},
        }}))
        .await;
    holder.until("TurnReady").await;
    asked
}

per_dialect!(
    an_approved_call_runs_with_its_hooks_and_feeds_the_model,
    a_denied_call_never_runs_and_no_tool_hook_fires,
);

async fn an_approved_call_runs_with_its_hooks_and_feeds_the_model(wire: Wire) {
    let env = Env::with_wire(
        Script::new()
            .tool("call_1", "shell", json!({"command": "touch ran.marker"}))
            .text("made it"),
        wire,
    )
    .await;
    let log = env.data_dir.join("hooks.log");
    env.append_init_lua(&hook_logger(&log));
    let _daemon = env.serve().await;
    let (mut holder, id) = Holder::open(&env, None).await;

    approve_one(&env, &mut holder, &id, true).await;

    assert!(env.work_dir.join("ran.marker").exists(), "the call ran");
    assert_eq!(
        lines(&log),
        ["tool.call shell call_1", "tool.result shell call_1 success"],
        "the hooks fire around the approved call"
    );
    let requests = env.server.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(result_ids(wire, &requests[1]), ["call_1"]);
    let record = env.store().peek(&id).await.expect("load the session");
    assert!(crate::harness::open_tool_uses(&record).is_empty());
}

async fn a_denied_call_never_runs_and_no_tool_hook_fires(wire: Wire) {
    let env = Env::with_wire(
        Script::new()
            .tool("call_1", "shell", json!({"command": "touch ran.marker"}))
            .text("as you wish"),
        wire,
    )
    .await;
    let log = env.data_dir.join("hooks.log");
    env.append_init_lua(&hook_logger(&log));
    let _daemon = env.serve().await;
    let (mut holder, id) = Holder::open(&env, None).await;

    approve_one(&env, &mut holder, &id, false).await;

    assert!(
        !env.work_dir.join("ran.marker").exists(),
        "the call never ran"
    );
    assert_eq!(lines(&log), Vec::<String>::new());
    // A denial ends the turn: the model is not asked again, and the denied
    // call is answered in the session so the next request is well formed.
    assert_eq!(env.server.request_count(), 1);
    let record = env.store().peek(&id).await.expect("load the session");
    assert!(crate::harness::open_tool_uses(&record).is_empty());
}
