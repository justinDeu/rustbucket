//! Child agents through the real daemon: cancelling a parent stops its
//! foreground child and the command the child runs, and a background child
//! that finishes wakes its idle parent with a notice.

use crate::harness::{Env, Holder, Reply, Script, open_tool_uses};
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
async fn cancelling_the_parent_stops_its_child_and_the_childs_command() {
    let sleep = unique_sleep();
    let command = sleep.clone();
    let env = Env::new(Script::with(move |_, body| {
        if for_agent(body, "runner") {
            Reply::Tools(vec![(
                "call_sleep".into(),
                "shell".into(),
                json!({ "command": command }),
            )])
        } else {
            Reply::Tools(vec![(
                "call_spawn".into(),
                "spawn".into(),
                json!({ "agent": "runner", "task": "wait a minute" }),
            )])
        }
    }))
    .await;
    env.append_init_lua(&agent_lua("runner", r#""shell""#));
    let _daemon = env.serve().await;
    let (mut holder, id) = Holder::open_with(&env, None, json!({"dangerous": true})).await;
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
    let finished = events
        .iter()
        .find(|(name, _)| name == "ChildFinished")
        .map(|(_, body)| body)
        .expect("the child's end is announced");
    assert_eq!(finished["child_session_id"], child_id.as_str());
    assert_eq!(finished["is_error"], true);
    assert!(
        events.iter().any(|(name, _)| name == "TurnCancelled"),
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
                json!({ "agent": "scout", "task": "find the parser", "background": true }),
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
async fn cancelling_the_parent_stops_a_child_that_waits_on_the_model() {
    let env = Env::new(Script::with(|_, body| {
        if for_agent(body, "runner") {
            Reply::Hang
        } else {
            Reply::Tools(vec![(
                "call_spawn".into(),
                "spawn".into(),
                json!({ "agent": "runner", "task": "think about it" }),
            )])
        }
    }))
    .await;
    env.append_init_lua(&agent_lua("runner", ""));
    let _daemon = env.serve().await;
    let (mut holder, id) = Holder::open(&env, None).await;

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
    let finished = events
        .iter()
        .find(|(name, _)| name == "ChildFinished")
        .map(|(_, body)| body)
        .expect("the child's end is announced");
    assert_eq!(finished["child_session_id"], child_id.as_str());
    assert_eq!(finished["is_error"], true);
    assert!(
        events.iter().any(|(name, _)| name == "TurnCancelled"),
        "{events:?}"
    );

    let parent = env.store().peek(&id).await.expect("load the parent");
    assert_eq!(open_tool_uses(&parent), Vec::<String>::new());
    let child = env.store().peek(&child_id).await.expect("load the child");
    assert_eq!(open_tool_uses(&child), Vec::<String>::new());
    // The parent can go on: nothing is left holding its turn.
    assert!(!holder.busy(&id).await);
}
