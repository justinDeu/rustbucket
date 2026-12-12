//! Plan mode through the real binary: the plan file is the one thing it
//! writes, `exit_plan` asks with four answers, each answer does what the
//! card says, and an input the user edited is the input that runs.

use crate::harness::{Env, Holder, Reply, Script, Wire, per_dialect, result_ids};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

const PLAN: &str = "1. Add the flag to cli.rs.\n2. Test it.";

async fn set_mode(holder: &mut Holder, id: &str, mode: &str) {
    holder
        .send(json!({"SetPermissionMode": {"session_id": id, "mode": mode}}))
        .await;
    holder.until("PermissionModeChanged").await;
}

/// Ask the model to plan, and return the plan card it raised.
async fn raise_plan_card(holder: &mut Holder, id: &str) -> Value {
    holder
        .send(json!({"SendMessage": {"session_id": id, "content": "plan it"}}))
        .await;
    let asked = holder.until("BatchApprovalRequested").await;
    let items = asked["items"].as_array().expect("items");
    assert_eq!(items.len(), 1, "{asked}");
    assert_eq!(items[0]["tool_name"], "exit_plan");
    items[0].clone()
}

async fn answer(holder: &mut Holder, id: &str, item: &Value, decision: Value) {
    let approval_id = item["approval_id"].as_str().expect("approval id");
    holder
        .send(json!({"BatchApprovalResponse": {
            "session_id": id,
            "decisions": {approval_id: decision},
        }}))
        .await;
}

fn plan_file(env: &Env, id: &str) -> std::path::PathBuf {
    env.store().plan_path(id)
}

/// Every event up to and including the next `TurnReady`, as event names with
/// their bodies.
async fn events_until_ready(holder: &mut Holder) -> Vec<(String, Value)> {
    let mut events = Vec::new();
    loop {
        let (name, body) = holder
            .next(crate::harness::CHILD_LIMIT)
            .await
            .expect("the turn ends");
        let done = name == "TurnReady";
        events.push((name, body));
        if done {
            return events;
        }
    }
}

fn asked_about(events: &[(String, Value)]) -> Vec<String> {
    events
        .iter()
        .filter(|(name, _)| name == "BatchApprovalRequested")
        .flat_map(|(_, body)| body["items"].as_array().cloned().unwrap_or_default())
        .filter_map(|item| item["tool_name"].as_str().map(str::to_string))
        .collect()
}

per_dialect!(
    an_approved_plan_switches_to_regular_and_the_model_carries_on,
    a_plan_sent_back_with_feedback_keeps_plan_mode,
    an_auto_approval_switches_to_auto_and_the_next_write_runs_unasked,
);

async fn an_approved_plan_switches_to_regular_and_the_model_carries_on(wire: Wire) {
    let env = Env::with_wire(
        Script::new()
            .tool("call_plan", "exit_plan", json!({ "plan": PLAN }))
            .text("carrying on"),
        wire,
    )
    .await;
    let _daemon = env.serve().await;
    let (mut holder, id) = Holder::open(&env, None).await;
    set_mode(&mut holder, &id, "plan").await;

    let card = raise_plan_card(&mut holder, &id).await;

    let choices: Vec<&str> = card["choices"]
        .as_array()
        .expect("choices")
        .iter()
        .map(|c| c["choice"].as_str().unwrap())
        .collect();
    assert_eq!(
        choices,
        ["plan_regular", "plan_auto", "plan_fresh", "plan_keep"]
    );
    assert_eq!(card["editable"], "plan");
    assert_eq!(
        std::fs::read_to_string(plan_file(&env, &id)).expect("the plan is saved at the ask"),
        PLAN
    );
    assert_eq!(env.server.request_count(), 1, "the model waits");

    answer(
        &mut holder,
        &id,
        &card,
        json!({"approved": true, "choice": "plan_regular"}),
    )
    .await;
    let changed = holder.until("PermissionModeChanged").await;
    assert_eq!(changed["mode"], "regular");
    holder.until("TurnReady").await;

    let requests = env.server.requests();
    assert_eq!(requests.len(), 2, "the turn went on");
    assert_eq!(result_ids(wire, &requests[1]), ["call_plan"]);
    assert!(
        requests[1]
            .to_string()
            .contains("permission mode is now regular"),
        "the model is told what changed"
    );
}

async fn a_plan_sent_back_with_feedback_keeps_plan_mode(wire: Wire) {
    let env = Env::with_wire(
        Script::new()
            .tool("call_plan", "exit_plan", json!({ "plan": PLAN }))
            .text("revising"),
        wire,
    )
    .await;
    let _daemon = env.serve().await;
    let (mut holder, id) = Holder::open(&env, None).await;
    set_mode(&mut holder, &id, "plan").await;
    let card = raise_plan_card(&mut holder, &id).await;

    answer(
        &mut holder,
        &id,
        &card,
        json!({"approved": true, "choice": "plan_keep", "reason": "split step 2 in two"}),
    )
    .await;
    // The turn that paused may announce its own end after the answer. The
    // result of the call is what tells the continuation from it.
    holder.until("ToolExecuted").await;
    holder.until("TurnReady").await;

    let requests = env.server.requests();
    assert_eq!(requests.len(), 2);
    assert!(requests[1].to_string().contains("split step 2 in two"));
    holder
        .send(json!({"ListPermissionModes": {"session_id": id}}))
        .await;
    let modes = holder.until("PermissionModeList").await;
    assert_eq!(modes["current"], "plan", "{modes}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_fresh_session_opens_with_the_plan_as_its_first_message() {
    let env = Env::new(
        Script::new()
            .tool("call_plan", "exit_plan", json!({ "plan": PLAN }))
            .text("starting from the plan"),
    )
    .await;
    let _daemon = env.serve().await;
    let (mut holder, id) = Holder::open(&env, None).await;
    set_mode(&mut holder, &id, "plan").await;
    let card = raise_plan_card(&mut holder, &id).await;

    answer(
        &mut holder,
        &id,
        &card,
        json!({"approved": true, "choice": "plan_fresh"}),
    )
    .await;
    let handoff = holder.until("PlanHandoff").await;
    holder.until("TurnReady").await;
    assert_eq!(handoff["source_session_id"], id.as_str());
    assert_eq!(env.server.request_count(), 1, "the planning session ended");
    let fresh_id = handoff["session_id"].as_str().expect("new session id");
    let prompt = handoff["prompt"].as_str().expect("prompt").to_string();
    assert!(prompt.contains(PLAN));

    // The client does what the TUI does: open it and send the prompt.
    let (mut second, opened) = Holder::open(&env, Some(fresh_id)).await;
    assert_eq!(opened, fresh_id);
    second
        .send(json!({"SendMessage": {"session_id": fresh_id, "content": prompt}}))
        .await;
    second.until("TurnReady").await;

    let requests = env.server.requests();
    assert_eq!(requests.len(), 2);
    let body = requests[1].to_string();
    assert!(body.contains("Add the flag to cli.rs"), "{body}");
    assert!(
        !body.contains("plan it"),
        "the new session has none of the planning: {body}"
    );
    assert_eq!(
        std::fs::read_to_string(plan_file(&env, fresh_id)).unwrap(),
        PLAN
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_mode_denies_a_write_outside_the_plan_file() {
    let env = Env::new(
        Script::new()
            .tool(
                "call_write",
                "write_file",
                json!({ "path": "other.txt", "content": "x" }),
            )
            .text("understood"),
    )
    .await;
    let _daemon = env.serve().await;
    let (mut holder, id) = Holder::open(&env, None).await;
    set_mode(&mut holder, &id, "plan").await;

    holder
        .send(json!({"SendMessage": {"session_id": id, "content": "make a file"}}))
        .await;
    holder.until("TurnReady").await;

    assert!(!env.work_dir.join("other.txt").exists());
    let requests = env.server.requests();
    assert_eq!(requests.len(), 2, "the denial went back to the model");
    assert!(
        requests[1].to_string().contains("exit_plan"),
        "the reason says how to go on"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_edited_command_is_the_command_that_runs() {
    let env = Env::new(
        Script::new()
            .tool(
                "call_shell",
                "shell",
                json!({ "command": "touch original.marker" }),
            )
            .text("done"),
    )
    .await;
    let _daemon = env.serve().await;
    let (mut holder, id) = Holder::open(&env, None).await;
    holder
        .send(json!({"SendMessage": {"session_id": id, "content": "go"}}))
        .await;
    let asked = holder.until("BatchApprovalRequested").await;
    let item = &asked["items"][0];
    assert_eq!(item["editable"], "command");

    answer(
        &mut holder,
        &id,
        item,
        json!({"approved": true, "input": {"command": "touch edited.marker"}}),
    )
    .await;
    holder.until("ToolExecuted").await;
    holder.until("TurnReady").await;

    assert!(env.work_dir.join("edited.marker").exists());
    assert!(!env.work_dir.join("original.marker").exists());
    let record = env.store().peek(&id).await.expect("load the session");
    let recorded = record
        .messages
        .iter()
        .flat_map(|m| m.content.iter())
        .find_map(|block| match block {
            rb_schema::transcript::ContentBlock::ToolResult {
                input: Some(input), ..
            } => Some(input.clone()),
            _ => None,
        })
        .expect("a result with its input");
    assert_eq!(recorded["command"], "touch edited.marker");
    assert!(
        env.server.requests()[1]
            .to_string()
            .contains("edited the `command` argument")
    );
}

async fn an_auto_approval_switches_to_auto_and_the_next_write_runs_unasked(wire: Wire) {
    let env = Env::with_wire(
        Script::new()
            .tool("call_plan", "exit_plan", json!({ "plan": PLAN }))
            .tool(
                "call_write",
                "write_file",
                json!({ "path": "made.txt", "content": "from the plan\n" }),
            )
            .text("done"),
        wire,
    )
    .await;
    // Auto runs with a reviewer the user named.
    env.append_init_lua(
        r#"rb.opt.permissions = { modes = { auto = { reviewer = { provider = "fake", model = "fake-1" } } } }"#,
    );
    let _daemon = env.serve().await;
    let (mut holder, id) = Holder::open(&env, None).await;
    set_mode(&mut holder, &id, "plan").await;
    let card = raise_plan_card(&mut holder, &id).await;

    answer(
        &mut holder,
        &id,
        &card,
        json!({"approved": true, "choice": "plan_auto"}),
    )
    .await;
    env.server.wait_for_requests(3).await;
    let events = holder.drain(std::time::Duration::from_millis(500)).await;

    let changed = events
        .iter()
        .find(|(name, _)| name == "PermissionModeChanged")
        .expect("the mode changed");
    assert_eq!(changed.1["mode"], "auto");
    assert_eq!(
        asked_about(&events),
        Vec::<String>::new(),
        "auto mode runs a write in the workspace without a card"
    );
    assert_eq!(
        std::fs::read_to_string(env.work_dir.join("made.txt")).expect("the write ran"),
        "from the plan\n"
    );
    assert_eq!(result_ids(wire, &env.server.requests()[2]).len(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_regular_approval_makes_the_next_write_ask() {
    let env = Env::new(
        Script::new()
            .tool("call_plan", "exit_plan", json!({ "plan": PLAN }))
            .tool(
                "call_write",
                "write_file",
                json!({ "path": "made.txt", "content": "from the plan\n" }),
            )
            .text("done"),
    )
    .await;
    let _daemon = env.serve().await;
    let (mut holder, id) = Holder::open(&env, None).await;
    set_mode(&mut holder, &id, "plan").await;
    let card = raise_plan_card(&mut holder, &id).await;

    answer(
        &mut holder,
        &id,
        &card,
        json!({"approved": true, "choice": "plan_regular"}),
    )
    .await;
    let asked = holder.until("BatchApprovalRequested").await;
    assert_eq!(asked["items"][0]["tool_name"], "write_file");
    assert!(
        !env.work_dir.join("made.txt").exists(),
        "nothing is written before the answer"
    );

    answer(
        &mut holder,
        &id,
        &asked["items"][0],
        json!({"approved": true}),
    )
    .await;
    holder.until("ToolExecuted").await;
    holder.until("TurnReady").await;
    assert!(env.work_dir.join("made.txt").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_denied_plan_stays_in_plan_mode_and_tells_the_model_why() {
    let env = Env::new(
        Script::new()
            .tool("call_plan", "exit_plan", json!({ "plan": PLAN }))
            .text("unused"),
    )
    .await;
    let _daemon = env.serve().await;
    let (mut holder, id) = Holder::open(&env, None).await;
    set_mode(&mut holder, &id, "plan").await;
    let card = raise_plan_card(&mut holder, &id).await;

    answer(
        &mut holder,
        &id,
        &card,
        json!({"approved": false, "reason": "not this quarter"}),
    )
    .await;
    holder.until("TurnReady").await;

    holder
        .send(json!({"ListPermissionModes": {"session_id": id}}))
        .await;
    let modes = holder.until("PermissionModeList").await;
    assert_eq!(modes["current"], "plan", "{modes}");
    assert_eq!(
        env.server.request_count(),
        1,
        "the turn ended at the denial"
    );
    let record = env.store().peek(&id).await.expect("load the session");
    let denial = record
        .messages
        .iter()
        .flat_map(|m| m.content.iter())
        .find_map(|block| match block {
            rb_schema::transcript::ContentBlock::ToolResult {
                tool_use_id,
                output,
                is_error,
                ..
            } if tool_use_id == "call_plan" => Some((output.clone(), *is_error)),
            _ => None,
        })
        .expect("the call has its result");
    assert!(
        denial.1 && denial.0.contains("not this quarter"),
        "{denial:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_mode_writes_the_plan_file_without_asking_and_refuses_the_rest() {
    let plan_path = Arc::new(Mutex::new(String::new()));
    let seen = plan_path.clone();
    let env = Env::new(Script::with(move |index, _| match index {
        0 => Reply::Tools(vec![(
            "call_plan_file".into(),
            "write_file".into(),
            json!({ "path": seen.lock().unwrap().clone(), "content": "draft" }),
        )]),
        1 => Reply::Tools(vec![(
            "call_other".into(),
            "write_file".into(),
            json!({ "path": "other.txt", "content": "x" }),
        )]),
        _ => Reply::Text("ok".into()),
    }))
    .await;
    let _daemon = env.serve().await;
    let (mut holder, id) = Holder::open(&env, None).await;
    set_mode(&mut holder, &id, "plan").await;
    // The path is only known once the session exists.
    *plan_path.lock().unwrap() = plan_file(&env, &id).to_string_lossy().into_owned();

    holder
        .send(json!({"SendMessage": {"session_id": id, "content": "draft the plan"}}))
        .await;
    let events = events_until_ready(&mut holder).await;

    assert_eq!(asked_about(&events), Vec::<String>::new());
    assert_eq!(
        std::fs::read_to_string(plan_file(&env, &id)).expect("the plan file was written"),
        "draft"
    );
    assert!(!env.work_dir.join("other.txt").exists());
    let record = env.store().peek(&id).await.expect("load the session");
    let results: Vec<(String, bool)> = record
        .messages
        .iter()
        .flat_map(|m| m.content.iter())
        .filter_map(|block| match block {
            rb_schema::transcript::ContentBlock::ToolResult {
                tool_use_id,
                is_error,
                ..
            } => Some((tool_use_id.clone(), *is_error)),
            _ => None,
        })
        .collect();
    assert_eq!(
        results,
        [
            ("call_plan_file".to_string(), false),
            ("call_other".to_string(), true)
        ]
    );
}
