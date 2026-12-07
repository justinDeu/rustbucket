//! Steering: what a user types while a turn runs reaches the model at the
//! right place, in the right order, and nothing is lost to a cancel, an
//! interrupt or a daemon restart. The binary, a daemon, a client that holds
//! the session (as the TUI does) and a fake model on every dialect.

use crate::harness::{
    Env, Holder, Reply, Script, Wire, call_ids, open_tool_uses, per_dialect, result_ids,
};
use rb_testing::TestDir;
use serde_json::{Value, json};
use std::path::Path;
use std::time::Duration;

/// What one item of a request says, in the order the model reads them.
#[derive(Debug, PartialEq, Eq)]
enum Item {
    Call(String),
    Result(String),
    User(String),
    /// A note the harness put in (a reminder or a system message).
    Other,
}

/// The request body as a flat list, whatever the dialect.
fn flow(wire: Wire, body: &Value) -> Vec<Item> {
    let mut items = Vec::new();
    let user_text = |content: &Value| -> Vec<String> {
        match content {
            Value::String(text) => vec![text.clone()],
            Value::Array(parts) => parts
                .iter()
                .filter_map(|p| p["text"].as_str().map(str::to_string))
                .collect(),
            _ => Vec::new(),
        }
    };
    let text_item = |text: String| {
        if text.starts_with("<reminder") {
            Item::Other
        } else {
            Item::User(text)
        }
    };
    match wire {
        Wire::OpenAiChat => {
            for message in body["messages"].as_array().into_iter().flatten() {
                match message["role"].as_str() {
                    Some("assistant") => {
                        for call in message["tool_calls"].as_array().into_iter().flatten() {
                            items.push(Item::Call(call["id"].as_str().unwrap_or("").into()));
                        }
                    }
                    Some("tool") => items.push(Item::Result(
                        message["tool_call_id"].as_str().unwrap_or("").into(),
                    )),
                    Some("user") => {
                        items.extend(user_text(&message["content"]).into_iter().map(text_item))
                    }
                    _ => {}
                }
            }
        }
        Wire::AnthropicMessages => {
            for message in body["messages"].as_array().into_iter().flatten() {
                let role = message["role"].as_str().unwrap_or("");
                for block in message["content"].as_array().into_iter().flatten() {
                    match block["type"].as_str() {
                        Some("tool_use") => {
                            items.push(Item::Call(block["id"].as_str().unwrap_or("").into()));
                        }
                        Some("tool_result") => items.push(Item::Result(
                            block["tool_use_id"].as_str().unwrap_or("").into(),
                        )),
                        Some("text") if role == "user" => {
                            items.push(text_item(block["text"].as_str().unwrap_or("").to_string()))
                        }
                        Some("text") if role == "system" => items.push(Item::Other),
                        _ => {}
                    }
                }
            }
        }
        Wire::OpenAiResponses => {
            for item in body["input"].as_array().into_iter().flatten() {
                match (item["type"].as_str(), item["role"].as_str()) {
                    (Some("function_call"), _) => {
                        items.push(Item::Call(item["call_id"].as_str().unwrap_or("").into()));
                    }
                    (Some("function_call_output"), _) => {
                        items.push(Item::Result(item["call_id"].as_str().unwrap_or("").into()))
                    }
                    (_, Some("user")) => {
                        items.extend(user_text(&item["content"]).into_iter().map(text_item));
                    }
                    (_, Some("developer")) => items.push(Item::Other),
                    _ => {}
                }
            }
        }
    }
    items
}

/// The text of the user messages in a request, in order.
fn users(wire: Wire, body: &Value) -> Vec<String> {
    flow(wire, body)
        .into_iter()
        .filter_map(|item| match item {
            Item::User(text) => Some(text),
            _ => None,
        })
        .collect()
}

async fn allow(holder: &mut Holder, id: &str) {
    holder
        .send(json!({"SetPermissionMode": {"session_id": id, "mode": "dangerous"}}))
        .await;
    holder.until("PermissionModeChanged").await;
}

fn submit(id: &str, text: &str, delivery: &str, msg: &str) -> Value {
    json!({"SubmitInput": {
        "session_id": id,
        "content": text,
        "delivery": delivery,
        "client_msg_id": msg,
    }})
}

/// A shell command that says it started and holds until the gate opens.
fn gated(started: &Path, gate: &Path) -> String {
    format!(
        "touch {}; until [ -e {} ]; do sleep 0.02; done; echo through",
        started.display(),
        gate.display()
    )
}

/// The daemon dies as it would in a crash: no shutdown, no goodbye.
async fn crash(mut daemon: tokio::process::Child) {
    daemon.start_kill().expect("kill the daemon");
    let _ = daemon.wait().await;
}

async fn wait_for_file(path: &Path) {
    for _ in 0..1500 {
        if path.exists() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("{} never appeared", path.display());
}

per_dialect!(a_steer_sent_during_a_tool_batch_arrives_after_both_results);

/// The acceptance case: a steer sent while the first of two tool calls runs
/// arrives after both results, in the next request of the same turn, and the
/// request before it did not have it.
async fn a_steer_sent_during_a_tool_batch_arrives_after_both_results(wire: Wire) {
    let marks = TestDir::new();
    let started = marks.join("started");
    let gate = marks.join("gate");
    let env = Env::with_wire(
        Script::new()
            .reply(Reply::Tools(vec![
                (
                    "call_1".into(),
                    "shell".into(),
                    json!({"command": gated(&started, &gate)}),
                ),
                (
                    "call_2".into(),
                    "shell".into(),
                    json!({"command": "echo two"}),
                ),
            ]))
            .text("both done, with tabs"),
        wire,
    )
    .await;
    let _daemon = env.serve().await;
    let (mut holder, id) = Holder::open_with(&env, None, json!({"dangerous": true})).await;
    allow(&mut holder, &id).await;

    holder.send(submit(&id, "run both", "steer", "m1")).await;
    let admitted = holder.until("InputAdmitted").await;
    assert_eq!(admitted["outcome"], "started", "{admitted}");
    wait_for_file(&started).await;

    holder
        .send(submit(&id, "and use tabs", "steer", "m2"))
        .await;
    let admitted = holder.until("InputAdmitted").await;
    assert_eq!(admitted["outcome"], "pending", "{admitted}");
    assert_eq!(admitted["seq"], 2);
    assert_eq!(env.server.request_count(), 1, "nothing goes out yet");

    std::fs::write(&gate, "").unwrap();
    let delivered = holder.until("InputDelivered").await;
    assert_eq!(delivered["client_msg_id"], "m2");
    assert_eq!(delivered["starts_turn"], false, "it joined the turn");
    holder.until("TurnReady").await;

    let requests = env.server.requests();
    assert_eq!(requests.len(), 2, "one turn, two requests");
    assert_eq!(users(wire, &requests[0]), ["run both"]);
    let items = flow(wire, &requests[1]);
    let at = |wanted: Item| items.iter().position(|i| *i == wanted);
    let steer = at(Item::User("and use tabs".into())).expect("the steer is in the request");
    assert!(at(Item::Result("call_1".into())).unwrap() < steer);
    assert!(at(Item::Result("call_2".into())).unwrap() < steer);
    assert_eq!(
        items[steer + 1..]
            .iter()
            .filter(|i| matches!(i, Item::User(_) | Item::Result(_) | Item::Call(_)))
            .count(),
        0,
        "nothing but notes follows the steer: {items:?}"
    );
    assert_eq!(
        call_ids(wire, &requests[1]),
        result_ids(wire, &requests[1]),
        "every call is answered"
    );
    let record = env.store().peek(&id).await.expect("load the session");
    assert_eq!(open_tool_uses(&record), Vec::<String>::new());
    // The session on disk holds the steer once, as a user message.
    let steers = record
        .messages
        .iter()
        .filter(|m| {
            m.role == rb_schema::transcript::Role::User
                && m.content.iter().any(|b| {
                    matches!(b, rb_schema::transcript::ContentBlock::Text { text } if text == "and use tabs")
                })
        })
        .count();
    assert_eq!(steers, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queued_messages_run_one_per_turn_in_the_order_they_were_admitted() {
    let marks = TestDir::new();
    let started = marks.join("started");
    let gate = marks.join("gate");
    let env = Env::new(
        Script::new()
            .tool(
                "call_1",
                "shell",
                json!({"command": gated(&started, &gate)}),
            )
            .text("first done")
            .text("second done")
            .text("third done"),
    )
    .await;
    let _daemon = env.serve().await;
    let (mut holder, id) = Holder::open_with(&env, None, json!({"dangerous": true})).await;
    allow(&mut holder, &id).await;

    holder.send(submit(&id, "first", "steer", "m1")).await;
    holder.until("InputAdmitted").await;
    wait_for_file(&started).await;
    holder.send(submit(&id, "second", "queue", "m2")).await;
    holder.until("InputAdmitted").await;
    holder.send(submit(&id, "third", "queue", "m3")).await;
    let admitted = holder.until("InputAdmitted").await;
    assert_eq!(admitted["seq"], 3);

    // What waits can be listed.
    holder.send(json!({"ListQueue": {"session_id": id}})).await;
    let queue = holder.until("InputQueue").await;
    let listed: Vec<&str> = queue["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|item| item["text"].as_str())
        .collect();
    assert!(listed.ends_with(&["second", "third"]), "{queue}");

    std::fs::write(&gate, "").unwrap();
    // Three turns end: the first, and one for each queued message.
    for turn in 1..=3 {
        holder.until("TurnReady").await;
        let _ = turn;
    }
    let requests = env.server.requests();
    assert_eq!(requests.len(), 4);
    assert_eq!(users(Wire::OpenAiChat, &requests[2]), ["first", "second"]);
    assert_eq!(
        users(Wire::OpenAiChat, &requests[3]),
        ["first", "second", "third"]
    );
}

per_dialect!(an_interrupt_leaves_no_orphan_tool_use);

async fn an_interrupt_leaves_no_orphan_tool_use(wire: Wire) {
    let marks = TestDir::new();
    let started = marks.join("started");
    let env = Env::with_wire(
        Script::new()
            .reply(Reply::Tools(vec![
                (
                    "call_1".into(),
                    "shell".into(),
                    json!({"command": format!("touch {}; sleep 30", started.display())}),
                ),
                (
                    "call_2".into(),
                    "shell".into(),
                    json!({"command": "echo never"}),
                ),
            ]))
            .text("switching course"),
        wire,
    )
    .await;
    let _daemon = env.serve().await;
    let (mut holder, id) = Holder::open_with(&env, None, json!({"dangerous": true})).await;
    allow(&mut holder, &id).await;

    holder
        .send(submit(&id, "start the long job", "steer", "m1"))
        .await;
    holder.until("InputAdmitted").await;
    wait_for_file(&started).await;
    holder
        .send(submit(&id, "stop, do this instead", "interrupt", "m2"))
        .await;
    holder.until("TurnCancelled").await;
    holder.until("TurnReady").await;
    // The new turn starts with the message, right behind the cancelled one.
    let delivered = holder.until("InputDelivered").await;
    assert_eq!(delivered["client_msg_id"], "m2");
    assert_eq!(delivered["starts_turn"], true);
    holder.until("TurnReady").await;

    let requests = env.server.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        call_ids(wire, &requests[1]),
        ["call_1", "call_2"],
        "the batch is replayed"
    );
    assert_eq!(
        result_ids(wire, &requests[1]),
        ["call_1", "call_2"],
        "and every call has its result, so the dialect takes the request"
    );
    assert_eq!(
        users(wire, &requests[1]),
        ["start the long job", "stop, do this instead"]
    );
    let record = env.store().peek(&id).await.expect("load the session");
    assert_eq!(open_tool_uses(&record), Vec::<String>::new());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_same_client_msg_id_twice_admits_once() {
    let env = Env::new(Script::new().text("one answer")).await;
    let _daemon = env.serve().await;
    let (mut holder, id) = Holder::open(&env, None).await;

    holder.send(submit(&id, "hello", "steer", "twice")).await;
    let first = holder.until("InputAdmitted").await;
    assert_eq!(first["outcome"], "started");
    holder.send(submit(&id, "hello", "steer", "twice")).await;
    let again = holder.until("InputAdmitted").await;
    assert_eq!(again["outcome"], "duplicate");
    assert_eq!(again["seq"], first["seq"]);
    holder.until("TurnReady").await;
    // Even after it was delivered and left the queue.
    holder.send(submit(&id, "hello", "queue", "twice")).await;
    let late = holder.until("InputAdmitted").await;
    assert_eq!(late["outcome"], "duplicate");
    assert!(
        holder
            .next(Duration::from_millis(300))
            .await
            .is_none_or(|(name, _)| name != "TurnReady"),
        "no second turn"
    );
    assert_eq!(env.server.request_count(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_daemon_restart_keeps_the_queued_messages() {
    let marks = TestDir::new();
    let started = marks.join("started");
    let env = Env::new(
        Script::new()
            .tool(
                "call_1",
                "shell",
                json!({"command": format!("touch {}; sleep 30", started.display())}),
            )
            .text("first queued answer")
            .text("second queued answer"),
    )
    .await;
    let daemon = env.serve().await;
    let (mut holder, id) = Holder::open_with(&env, None, json!({"dangerous": true})).await;
    allow(&mut holder, &id).await;
    holder
        .send(submit(&id, "start the long job", "steer", "m1"))
        .await;
    holder.until("InputAdmitted").await;
    wait_for_file(&started).await;
    holder.send(submit(&id, "then this", "queue", "q1")).await;
    holder.until("InputAdmitted").await;
    holder.send(submit(&id, "and this", "steer", "q2")).await;
    holder.until("InputAdmitted").await;

    // The daemon dies with the turn running and two messages waiting.
    drop(holder);
    crash(daemon).await;
    let queue_file = std::fs::read_dir(env.data_dir.join("sessions"))
        .unwrap()
        .flatten()
        .map(|workspace| workspace.path().join(&id).join("queue.json"))
        .find(|path| path.is_file())
        .expect("the queue is in the session's directory");
    let saved: Value = serde_json::from_str(&std::fs::read_to_string(queue_file).unwrap()).unwrap();
    assert_eq!(saved["items"].as_array().unwrap().len(), 2, "{saved}");

    let _daemon = env.serve().await;
    let (mut holder, resumed) = Holder::open(&env, Some(&id)).await;
    assert_eq!(resumed, id);
    let queue = holder.until("InputQueue").await;
    let texts: Vec<&str> = queue["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|item| item["text"].as_str())
        .collect();
    assert_eq!(texts, ["then this", "and this"]);
    // The repeat check survived: the same id is not admitted twice.
    holder.send(submit(&id, "then this", "queue", "q1")).await;
    assert_eq!(holder.until("InputAdmitted").await["outcome"], "duplicate");
    assert_eq!(env.server.request_count(), 1, "nothing started by itself");

    holder.send(json!({"RunQueue": {"session_id": id}})).await;
    holder.until("TurnReady").await;
    // The queued message started a turn, and the steer that waited for the
    // lost one joined it.
    let requests = env.server.requests();
    assert_eq!(requests.len(), 2);
    let sent = users(Wire::OpenAiChat, &requests[1]);
    assert_eq!(&sent[sent.len() - 2..], ["then this", "and this"]);
    let record = env.store().peek(&id).await.expect("load the session");
    assert_eq!(open_tool_uses(&record), Vec::<String>::new());
    // The queue is empty on disk again.
    holder.send(json!({"ListQueue": {"session_id": id}})).await;
    assert_eq!(holder.until("InputQueue").await["items"], json!([]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_comment_on_an_approval_reaches_the_model_after_the_result() {
    let env = Env::new(
        Script::new()
            .tool("call_1", "shell", json!({"command": "echo ran"}))
            .text("quietly done"),
    )
    .await;
    let _daemon = env.serve().await;
    let (mut holder, id) = Holder::open(&env, None).await;
    holder
        .send(json!({"SendMessage": {"session_id": id, "content": "run it"}}))
        .await;
    let request = holder.until("BatchApprovalRequested").await;
    let approval_id = request["items"][0]["approval_id"]
        .as_str()
        .unwrap()
        .to_string();
    holder
        .send(json!({"BatchApprovalResponse": {
            "session_id": id,
            "decisions": { approval_id: {
                "approved": true,
                "scope": "once",
                "reason": "but keep the output short",
            }},
        }}))
        .await;
    holder.until("TurnReady").await;

    let requests = env.server.requests();
    assert_eq!(requests.len(), 2);
    let items = flow(Wire::OpenAiChat, &requests[1]);
    let result = items
        .iter()
        .position(|i| *i == Item::Result("call_1".into()))
        .expect("the result");
    let comment = items
        .iter()
        .position(|i| *i == Item::User("but keep the output short".into()))
        .expect("the comment is a user message");
    assert!(comment > result);
}
