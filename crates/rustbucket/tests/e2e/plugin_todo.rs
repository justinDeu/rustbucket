//! The `todo` plugin through the real binary: the model's `todo_write` call
//! reaches the clients, a rewind and a resume bring the right list back, and
//! a headless run works with the tool.

use crate::harness::{Env, Holder, Script};
use serde_json::{Value, json};
use std::time::Duration;

const QUIET: Duration = Duration::from_millis(300);

fn item(content: &str, status: &str) -> Value {
    json!({ "content": content, "status": status })
}

/// The `todo` payloads of `items` among `events`, oldest first.
fn lists(events: &[(String, Value)]) -> Vec<Value> {
    events
        .iter()
        .filter(|(name, body)| {
            name == "Plugin" && body["plugin"] == "todo" && body["name"] == "items"
        })
        .map(|(_, body)| body["payload"].clone())
        .collect()
}

/// Send `text` and read until the turn is over, returning every event of it.
/// A turn that stops for an approval fails the scenario: `todo_write` asks
/// for none.
async fn turn(holder: &mut Holder, id: &str, text: &str) -> Vec<(String, Value)> {
    holder
        .send(json!({ "SendMessage": { "session_id": id, "content": text } }))
        .await;
    let mut events = Vec::new();
    loop {
        let (name, body) = holder
            .next(Duration::from_secs(30))
            .await
            .expect("the turn ends");
        assert!(
            !name.contains("Approval"),
            "todo_write asked for an approval: {name} {body}"
        );
        let done = name == "TurnReady";
        events.push((name, body));
        if done {
            return events;
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_call_reaches_the_clients_and_a_rewind_and_a_resume_bring_back_the_right_list() {
    let first = json!({ "todos": [item("write", "in_progress"), item("test", "pending")] });
    let second = json!({ "todos": [item("write", "completed"), item("test", "in_progress"), item("ship", "pending")] });
    let env = Env::new(
        Script::new()
            .tool("c1", "todo_write", first)
            .text("noted")
            .tool("c2", "todo_write", second)
            .text("updated")
            .tool("c3", "todo_write", json!({ "todos": [] }))
            .text("cleared")
            .text("I see the list."),
    )
    .await;
    let _daemon = env.serve().await;
    let (mut holder, id) = Holder::open(&env, None).await;
    holder.drain(QUIET).await;

    // The model's list reaches the client as the call runs, in the regular
    // mode, with no approval.
    let events = turn(&mut holder, &id, "plan it").await;
    assert_eq!(
        lists(&events),
        [json!([
            item("write", "in_progress"),
            item("test", "pending")
        ])]
    );
    let events = turn(&mut holder, &id, "keep going").await;
    let after_second = json!([
        item("write", "completed"),
        item("test", "in_progress"),
        item("ship", "pending")
    ]);
    assert_eq!(lists(&events), std::slice::from_ref(&after_second));

    // The model read one line, and the card has the data for its renderer.
    let results: Vec<&Value> = events
        .iter()
        .filter(|(name, _)| name == "MessageAdded")
        .map(|(_, body)| &body["message"])
        .filter(|message| message["role"] == "Tool")
        .collect();
    let block = &results[0]["content"][0];
    assert_eq!(
        block["output"],
        "Todo list updated: 1 of 3 completed, 1 in progress."
    );
    assert_eq!(block["display"]["total"], 3);
    assert_eq!(block["display"]["changes"][0]["op"], "completed");

    // A client that attaches now is sent the list with the attach.
    let mut late = Holder::connect(&env).await;
    late.send(json!({ "AttachSession": { "session_id": id } }))
        .await;
    late.until("AttachAccepted").await;
    assert_eq!(lists(&late.drain(QUIET).await), [after_second]);

    // A rewind past the second call does not touch the daemon's copy, so the
    // UI half asks for a sync, and every client then holds the first list.
    holder
        .send(json!({ "ListTurns": { "session_id": id } }))
        .await;
    let list = holder.until("TurnList").await;
    let turns = list["turns"].as_array().unwrap();
    assert_eq!(turns.len(), 2);
    holder
        .send(json!({ "RewindSession": {
            "session_id": id,
            "message_id": turns[1]["message_id"],
            "expected_revision": list["revision"],
        }}))
        .await;
    holder.until("SessionRewound").await;
    holder.drain(QUIET).await;
    holder
        .send(json!({ "PluginRequest": {
            "session_id": id, "plugin": "todo", "method": "sync", "params": {}, "id": 7,
        }}))
        .await;
    let mut seen = Vec::new();
    let reply = loop {
        let (name, body) = holder.next(Duration::from_secs(10)).await.expect("a reply");
        if name == "PluginReply" {
            break body;
        }
        seen.push((name, body));
    };
    assert_eq!(reply["result"], json!({ "items": 2 }), "{reply}");
    assert_eq!(
        lists(&seen),
        [json!([
            item("write", "in_progress"),
            item("test", "pending")
        ])]
    );

    // Clearing the list tells the clients to forget it.
    let events = turn(&mut holder, &id, "done now").await;
    assert_eq!(lists(&events), [Value::Null]);

    // A resume in a later daemon shows the list the session ended with: none
    // after the clear, so go back to the first turn first.
    holder
        .send(json!({ "ListTurns": { "session_id": id } }))
        .await;
    let list = holder.until("TurnList").await;
    let turns = list["turns"].as_array().unwrap();
    holder
        .send(json!({ "RewindSession": {
            "session_id": id,
            "message_id": turns[1]["message_id"],
            "expected_revision": list["revision"],
        }}))
        .await;
    holder.until("SessionRewound").await;
    holder
        .send(json!({ "CloseSession": { "session_id": id } }))
        .await;
    holder.until("SessionClosed").await;
    let (mut resumed, same) = Holder::open(&env, Some(&id)).await;
    assert_eq!(same, id);
    assert_eq!(
        lists(&resumed.drain(QUIET).await),
        [json!([
            item("write", "in_progress"),
            item("test", "pending")
        ])],
        "the resumed session shows its list at once"
    );
    turn(&mut resumed, &id, "what remains?").await;
    let requests = env.server.requests();
    let request = requests.last().expect("the resumed turn").to_string();
    assert!(request.contains("These are the items of your todo list:"));
    assert!(request.contains("[ ] write (in progress)"));
    assert!(request.contains("[ ] test"));
    assert!(!request.contains("[ ] ship"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_headless_run_offers_the_tool_and_answers_the_call_with_one_line() {
    let env = Env::new(
        Script::new()
            .tool(
                "c1",
                "todo_write",
                json!({ "todos": [item("a", "completed"), item("b", "pending")] }),
            )
            .text("all noted"),
    )
    .await;
    let out = env.rb(&["run", "--output-format", "json", "plan"]).await;
    assert_eq!(out.code, Some(0), "stderr: {}", out.stderr);
    let requests = env.server.requests();
    assert_eq!(requests.len(), 2);
    let offered: Vec<&str> = requests[0]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|tool| tool["function"]["name"].as_str())
        .collect();
    assert!(offered.contains(&"todo_write"), "{offered:?}");
    let second = requests[1].to_string();
    assert!(
        second.contains("Todo list updated: 1 of 2 completed, 0 in progress."),
        "{second}"
    );
}
