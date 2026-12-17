//! A parent interrupt detaches a running child. Cancelling the child
//! itself stops it, including its command. A background result wakes
//! the idle parent.

use crate::harness::{
    Env, Holder, Reply, Script, Wire, call_ids, open_tool_uses, per_dialect, result_ids,
};
use serde_json::{Value, json};
use std::time::{Duration, Instant};

/// An agent whose prompt names it, so the fake model can tell its requests
/// from the parent's.
fn agent_lua(name: &str, tools: &str) -> String {
    format!(
        r#"rb.agents.register("{name}", {{
  label = "{name}",
  description = "the {name} agent",
  prompt = "[agent {name}]",
  tools = {{ {tools} }},
  spawn = {{ allow = {{}}, max_depth = 0 }},
}})"#
    )
}

fn for_agent(body: &Value, name: &str) -> bool {
    body.to_string().contains(&format!("[agent {name}]"))
}

per_dialect!(a_headless_run_waits_for_its_fork_and_sends_every_tool_result);

async fn a_headless_run_waits_for_its_fork_and_sends_every_tool_result(wire: Wire) {
    let env = Env::with_wire(
        Script::new()
            .reply(Reply::Tools(vec![
                (
                    "fork_it".into(),
                    "spawn".into(),
                    json!({"agent": "fork", "task": "find the parser"}),
                ),
                (
                    "read_it".into(),
                    "read_file".into(),
                    json!({"path": "notes.txt"}),
                ),
            ]))
            .text("child found src/parser.rs")
            .text("parent done"),
        wire,
    )
    .await;
    env.write_file("notes.txt", "parent notes");
    let out = env.rb(&["run", "--dangerous", "delegate it"]).await;
    assert_eq!(out.code, Some(0), "{out:?}");
    assert_eq!(out.stdout.trim(), "parent done");
    let requests = env.server.requests();
    assert_eq!(requests.len(), 3);
    for request in &requests[1..] {
        assert_eq!(call_ids(wire, request), ["fork_it", "read_it"]);
        assert_eq!(result_ids(wire, request), ["fork_it", "read_it"]);
    }
    let fork = requests[1].to_string();
    assert!(
        fork.contains("Your task: find the parser") && fork.contains("Not run in this fork."),
        "{fork}"
    );
    let lead = requests[2].to_string();
    assert!(
        lead.contains("child found src/parser.rs") && lead.contains("parent notes"),
        "{lead}"
    );
}

/// The fake holds any started child so the two launch attempts overlap.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn parallel_forks_share_the_live_limit() {
    let env = Env::new(Script::with(|n, body| {
        if n == 0 {
            Reply::Tools(
                ["a", "b"]
                    .map(|id| {
                        (
                            id.into(),
                            "spawn".into(),
                            json!({"agent": "fork", "task": id}),
                        )
                    })
                    .to_vec(),
            )
        } else if body.to_string().contains("You are a fork of the session") {
            Reply::Hang
        } else {
            Reply::Text("launched".into())
        }
    }))
    .await;
    env.append_init_lua("rb.opt.spawn = { max_live = 1 }");
    let _daemon = env.serve().await;
    let (mut holder, id) = Holder::open_as(&env, Some("tui"), None, json!({})).await;
    holder
        .send(json!({"SendMessage":{"session_id": id, "content":"delegate both"}}))
        .await;
    holder.until("TurnReady").await;
    env.server.wait_for_requests(3).await;
    let requests = env.server.requests();
    let lead = requests
        .iter()
        .find(|r| r.to_string().contains("rb.opt.spawn.max_live limit of 1"))
        .expect("one launch was refused");
    let replies: Vec<_> = lead["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "tool")
        .map(|m| m["content"].as_str().unwrap())
        .collect();
    assert_eq!(replies.len(), 2);
    assert_eq!(
        replies
            .iter()
            .filter(|r| r.contains("spawn_id") && r.contains("running"))
            .count(),
        1
    );
    assert_eq!(
        replies
            .iter()
            .filter(|r| r.contains("too many live child agents"))
            .count(),
        1
    );
    let child = replies
        .iter()
        .find_map(|reply| serde_json::from_str::<Value>(reply).ok())
        .expect("the launch acknowledgement");
    holder
        .send(json!({"CancelAgent":{"session_id": id, "child_session_id": child["spawn_id"]}}))
        .await;
    holder.until("ChildFinished").await;
    holder.until("TurnReady").await;
}

/// A `sleep` with a duration no other process has, to find it by.
fn unique_sleep() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .subsec_nanos();
    format!("sleep 60.{nanos:09}")
}

fn running(command: &str) -> bool {
    std::process::Command::new("pgrep")
        .args(["-f", command])
        .output()
        .map(|out| out.status.success())
        .unwrap_or(false)
}

async fn until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelling_a_foreground_child_stops_its_command() {
    let sleep = unique_sleep();
    let command = sleep.clone();
    let env = Env::new(Script::with(move |_, body| {
        if for_agent(body, "runner") {
            Reply::Tools(vec![(
                "call_sleep".into(),
                "shell".into(),
                json!({ "command": command }),
            )])
        } else if body.to_string().contains("call_spawn") {
            Reply::Text("stopped".into())
        } else {
            Reply::Tools(vec![(
                "call_spawn".into(),
                "spawn".into(),
                json!({ "agent": "runner", "background": false, "task": "wait a minute" }),
            )])
        }
    }))
    .await;
    env.append_init_lua(&agent_lua("runner", r#""shell""#));
    let _daemon = env.serve().await;
    let (mut holder, id) =
        Holder::open_as(&env, Some("tui"), None, json!({"dangerous": true})).await;
    holder
        .send(json!({"SetPermissionMode": {"session_id": id, "mode": "dangerous"}}))
        .await;
    holder.until("PermissionModeChanged").await;

    holder
        .send(json!({"SendMessage": {"session_id": id, "content": "delegate"}}))
        .await;
    let spawned = holder.until("ChildSpawned").await;
    let child_id = spawned["child_session_id"]
        .as_str()
        .expect("child id")
        .to_string();
    until("the child's command to start", || running(&sleep)).await;

    holder
        .send(json!({"CancelAgent": {"session_id": id, "child_session_id": child_id}}))
        .await;
    let mut events = Vec::new();
    loop {
        let (name, body) = holder
            .next(rb_testing::HANG_LIMIT)
            .await
            .expect("the turn winds down");
        if name == "TurnReady" {
            break;
        }
        events.push((name, body));
    }
    let finished = events
        .iter()
        .find(|(name, _)| name == "ChildFinished")
        .map(|(_, body)| body)
        .expect("the child's end is announced");
    assert_eq!(finished["child_session_id"], child_id.as_str());
    assert_eq!(finished["is_error"], true);
    assert!(
        !events.iter().any(|(name, _)| name == "TurnCancelled"),
        "{events:?}"
    );
    until("the child's command to be gone", || !running(&sleep)).await;

    // Both sessions on disk can be sent again: every call has its result.
    let parent = env.store().peek(&id).await.expect("load the parent");
    assert_eq!(open_tool_uses(&parent), Vec::<String>::new());
    let child = env.store().peek(&child_id).await.expect("load the child");
    assert_eq!(open_tool_uses(&child), Vec::<String>::new());
    assert_eq!(child.parent_id.as_deref(), Some(id.as_str()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_background_child_wakes_its_idle_parent() {
    let env = Env::new(Script::with(|_, body| {
        let text = body.to_string();
        if for_agent(body, "scout") {
            // Late enough that the parent's turn has ended.
            Reply::After(
                Duration::from_millis(1500),
                Box::new(Reply::Text("the parser is in src/parse.rs".into())),
            )
        } else if text.contains("<agent id=") {
            Reply::Text("noted".into())
        } else if text.contains("call_async") {
            Reply::Text("started a scout".into())
        } else {
            Reply::Tools(vec![(
                "call_async".into(),
                "spawn".into(),
                json!({ "agent": "scout", "task": "find the parser" }),
            )])
        }
    }))
    .await;
    env.append_init_lua(&agent_lua("scout", ""));
    let _daemon = env.serve().await;
    let (mut holder, id) = Holder::open(&env, None).await;

    holder
        .send(json!({"SendMessage": {"session_id": id, "content": "scout it"}}))
        .await;
    holder.until("TurnReady").await;

    // The scout ends after the parent went idle: a wake turn carries it.
    env.server.wait_for_requests(4).await;
    holder.until("TurnReady").await;
    let wake = env.server.requests()[3].to_string();
    assert!(wake.contains("<agent id="), "{wake}");
    assert!(wake.contains("the parser is in src/parse.rs"), "{wake}");

    let record = env.store().peek(&id).await.expect("load the session");
    let notices = record
        .messages
        .iter()
        .flat_map(|m| m.content.iter())
        .filter(|block| {
            matches!(
                block,
                rb_schema::transcript::ContentBlock::Reminder { kind, .. } if kind == "agent"
            )
        })
        .count();
    assert_eq!(notices, 1, "the notice is kept with the session");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interrupting_the_parent_detaches_a_child_waiting_on_the_model() {
    let env = Env::new(Script::with(|_, body| {
        if for_agent(body, "runner") {
            Reply::Hang
        } else if body.to_string().contains("call_spawn") {
            Reply::Text("stopped".into())
        } else {
            Reply::Tools(vec![(
                "call_spawn".into(),
                "spawn".into(),
                json!({ "agent": "runner", "background": false, "task": "think about it" }),
            )])
        }
    }))
    .await;
    env.append_init_lua(&agent_lua("runner", ""));
    let _daemon = env.serve().await;
    let (mut holder, id) = Holder::open_as(&env, Some("tui"), None, json!({})).await;

    holder
        .send(json!({"SendMessage": {"session_id": id, "content": "delegate"}}))
        .await;
    let spawned = holder.until("ChildSpawned").await;
    let child_id = spawned["child_session_id"]
        .as_str()
        .expect("child id")
        .to_string();
    // The child's request is in flight and unanswered.
    env.server.wait_for_requests(2).await;

    holder.send(json!({"CancelTurn": {"session_id": id}})).await;
    let mut events = Vec::new();
    loop {
        let (name, body) = holder
            .next(rb_testing::HANG_LIMIT)
            .await
            .expect("the turn winds down");
        if name == "TurnReady" {
            break;
        }
        events.push((name, body));
    }
    assert!(events.iter().any(|(name, _)| name == "TurnCancelled"));
    assert!(!events.iter().any(|(name, _)| name == "ChildFinished"));
    // The session remains busy because the child is running. Its
    // parent can still take and answer another message.
    assert!(holder.busy(&id).await);
    holder
        .send(json!({"SendMessage": {"session_id": id, "content": "new instructions"}}))
        .await;
    holder.until("TurnReady").await;
    assert!(
        env.server.requests()[2]
            .to_string()
            .contains("new instructions")
    );
    let parent = env.store().peek(&id).await.expect("load the parent");
    assert_eq!(open_tool_uses(&parent), Vec::<String>::new());
    assert!(
        parent
            .messages
            .iter()
            .flat_map(|m| &m.content)
            .any(|block| {
                matches!(block, rb_schema::transcript::ContentBlock::ToolResult { output, .. }
            if output.contains(&child_id) && output.contains("running"))
            })
    );

    holder
        .send(json!({"CancelAgent": {"session_id": id, "child_session_id": child_id}}))
        .await;
    let finished = holder.until("ChildFinished").await;
    assert_eq!(finished["child_session_id"], child_id.as_str());
    assert_eq!(finished["is_error"], true);
    holder.until("TurnReady").await;
    assert!(!holder.busy(&id).await);
    let child = env.store().peek(&child_id).await.expect("load the child");
    assert_eq!(open_tool_uses(&child), Vec::<String>::new());
}
