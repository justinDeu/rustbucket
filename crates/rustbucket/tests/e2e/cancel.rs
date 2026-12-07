//! `CancelTurn` mid-stream and mid-tool. Either way the session on disk is
//! one the next request can be built from: every `tool_use` has its
//! `tool_result`.

use crate::harness::{Env, Holder, Reply, Script, Wire, open_tool_uses, per_dialect};
use serde_json::json;
use std::time::Duration;

per_dialect!(cancel_during_a_stream_leaves_no_open_tool_use);

/// A tool call the dialect's parser has seen the start of is not left open
/// when the stream is cancelled.
async fn cancel_during_a_stream_leaves_no_open_tool_use(wire: Wire) {
    // The model starts a tool call, then goes quiet mid-arguments.
    let env = Env::with_wire(
        Script::new()
            .reply(
                Reply::Tools(vec![(
                    "call_1".into(),
                    "read_file".into(),
                    json!({"path": "notes.txt"}),
                )])
                .stall(2, Duration::from_secs(120)),
            )
            .text("after the cancel"),
        wire,
    )
    .await;
    let _daemon = env.serve().await;
    let (mut holder, id) = Holder::open(&env, None).await;

    holder
        .send(json!({"SendMessage": {"session_id": id, "content": "read it"}}))
        .await;
    holder.until("AssistantToolUseStart").await;
    holder.send(json!({"CancelTurn": {"session_id": id}})).await;
    holder.until("TurnCancelled").await;
    holder.until("TurnReady").await;

    let record = env.store().peek(&id).await.expect("load the session");
    assert_eq!(open_tool_uses(&record), Vec::<String>::new());

    // The session goes on: the next request is accepted and answered.
    holder
        .send(json!({"SendMessage": {"session_id": id, "content": "again"}}))
        .await;
    holder.until("TurnReady").await;
    assert_eq!(env.server.request_count(), 2);
    let record = env.store().peek(&id).await.expect("load the session");
    assert_eq!(open_tool_uses(&record), Vec::<String>::new());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_during_a_tool_stops_it_and_answers_the_call() {
    let env = Env::new(
        Script::new()
            .tool("call_1", "shell", json!({"command": "sleep 30"}))
            .text("after the cancel"),
    )
    .await;
    let _daemon = env.serve().await;
    let (mut holder, id) = Holder::open_with(&env, None, json!({"dangerous": true})).await;
    holder
        .send(json!({"SetPermissionMode": {"session_id": id, "mode": "dangerous"}}))
        .await;
    holder.until("PermissionModeChanged").await;

    holder
        .send(json!({"SendMessage": {"session_id": id, "content": "wait a while"}}))
        .await;
    holder.until("AssistantMessageFinished").await;
    // Let the shell start the command.
    tokio::time::sleep(Duration::from_millis(500)).await;
    holder.send(json!({"CancelTurn": {"session_id": id}})).await;
    holder.until("TurnCancelled").await;
    holder.until("TurnReady").await;

    let record = env.store().peek(&id).await.expect("load the session");
    assert_eq!(open_tool_uses(&record), Vec::<String>::new());
    assert_eq!(env.server.request_count(), 1, "no request after the cancel");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_before_the_model_answers_ends_the_turn() {
    // The server takes the request and never replies, as a model does while
    // it thinks before its first token.
    let env = Env::new(Script::new().reply(Reply::Hang).text("after the cancel")).await;
    let _daemon = env.serve().await;
    let (mut holder, id) = Holder::open(&env, None).await;

    holder
        .send(json!({"SendMessage": {"session_id": id, "content": "think about it"}}))
        .await;
    env.server.wait_for_requests(1).await;
    holder.send(json!({"CancelTurn": {"session_id": id}})).await;
    let mut events = Vec::new();
    loop {
        let (name, _) = holder
            .next(rb_testing::HANG_LIMIT)
            .await
            .unwrap_or_else(|| panic!("the turn never ended after the cancel; saw {events:?}"));
        if name == "TurnReady" {
            break;
        }
        events.push(name);
    }
    assert!(events.contains(&"TurnCancelled".to_string()), "{events:?}");
    assert!(!holder.busy(&id).await, "the turn slot is free");

    // The session goes on.
    holder
        .send(json!({"SendMessage": {"session_id": id, "content": "again"}}))
        .await;
    holder.until("TurnReady").await;
    assert_eq!(env.server.request_count(), 2);
}
