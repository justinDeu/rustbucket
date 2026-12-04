//! `rb.session` and `rb.inject` through the real binary: what a Lua hook keeps
//! in a session follows the conversation through rewind and resume on disk,
//! a queued note reaches the model, and a hook names the session.

use crate::harness::{Env, Holder, Script};
use rb_schema::session::{SessionRecord, SessionTitle};
use serde_json::{Value, json};

const OK: Option<i32> = Some(0);

/// Counts the turns that ended in plugin state and keeps a record of each.
/// `turn.complete` runs before the turn is over, so every write is in the
/// log by the time a client sees `TurnReady`.
const COUNTER: &str = r#"
rb.on("turn.complete", function(ctx)
  local n = (rb.session.state.get("turns") or 0) + 1
  rb.session.state.set("turns", n)
  rb.session.append("turn", { n = n })
end)
"#;

async fn say(holder: &mut Holder, id: &str, text: &str) {
    holder
        .send(json!({"SendMessage": {"session_id": id, "content": text}}))
        .await;
    holder.until("TurnReady").await;
}

/// The counts the session's `turn` records hold, and the `turns` state.
fn counted(record: &SessionRecord) -> (Vec<u64>, Option<Value>) {
    let records = record
        .entries
        .iter()
        .filter(|entry| entry.kind == "turn")
        .map(|entry| entry.data["n"].as_u64().unwrap())
        .collect();
    let state = record
        .entries
        .iter()
        .rev()
        .find(|entry| entry.kind == "__state" && entry.data["key"] == "turns")
        .map(|entry| entry.data["value"].clone());
    (records, state)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_a_hook_keeps_follows_the_conversation_through_rewind_and_resume() {
    let env = Env::new(
        Script::new()
            .text("answer one")
            .text("answer two")
            .text("answer three")
            .text("answer four"),
    )
    .await;
    env.append_init_lua(COUNTER);
    let _daemon = env.serve().await;
    let (mut holder, id) = Holder::open(&env, None).await;
    for text in ["one", "two", "three"] {
        say(&mut holder, &id, text).await;
    }

    holder.send(json!({"ListTurns": {"session_id": id}})).await;
    let list = holder.until("TurnList").await;
    let turns = list["turns"].as_array().unwrap();
    assert_eq!(turns.len(), 3);
    holder
        .send(json!({"RewindSession": {
            "session_id": id,
            "message_id": turns[2]["message_id"],
            "expected_revision": list["revision"],
        }}))
        .await;
    holder.until("SessionRewound").await;

    // Closing the session writes what the log lacks.
    holder
        .send(json!({"CloseSession": {"session_id": id}}))
        .await;
    holder.until("SessionClosed").await;
    let record = env.store().peek(&id).await.expect("the session on disk");
    assert_eq!(
        counted(&record),
        (vec![1, 2], Some(json!(2))),
        "turn three's record and count went with its messages: {:?}",
        record.entries
    );
    assert!(
        record
            .entries
            .iter()
            .all(|e| e.at_message <= record.messages.len())
    );

    // A resume starts from the restored count.
    let out = env
        .rb(&["run", "--resume", &id, "--output-format", "json", "four"])
        .await;
    assert_eq!(out.code, OK, "stderr: {}", out.stderr);
    let record = env.store().peek(&id).await.unwrap();
    assert_eq!(counted(&record), (vec![1, 2, 3], Some(json!(3))));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn entries_are_in_no_request_to_the_model() {
    let env = Env::new(Script::new().text("one").text("two")).await;
    env.append_init_lua(COUNTER);
    let first = env.rb(&["run", "--output-format", "json", "hello"]).await;
    assert_eq!(first.code, OK, "stderr: {}", first.stderr);
    let id = first.json()["session_id"].as_str().unwrap().to_string();
    let second = env
        .rb(&["run", "--resume", &id, "--output-format", "json", "again"])
        .await;
    assert_eq!(second.code, OK, "stderr: {}", second.stderr);

    let body = env.server.requests()[1].to_string();
    for word in ["__state", "at_message", r#"\"n\":1"#] {
        assert!(!body.contains(word), "{word} in {body}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_note_a_hook_queues_reaches_the_model() {
    let env = Env::new(Script::new().text("noted")).await;
    env.append_init_lua(
        r#"
rb.on("prompt.submit", function(ctx)
  rb.inject.queue({ key = "today", kind = "date", text = "It is Tuesday." })
end)
"#,
    );
    let out = env.rb(&["run", "--output-format", "json", "hello"]).await;
    assert_eq!(out.code, OK, "stderr: {}", out.stderr);

    let body = env.server.requests()[0].to_string();
    assert!(
        body.contains(r#"<reminder source=\"user\" kind=\"date\">"#),
        "{body}"
    );
    assert!(body.contains("It is Tuesday."), "{body}");
    let id = out.json()["session_id"].as_str().unwrap().to_string();
    let record = env.store().peek(&id).await.unwrap();
    assert!(
        record
            .messages
            .iter()
            .any(|m| m.content.iter().any(|b| matches!(
                b,
                rb_schema::transcript::ContentBlock::Reminder { key, .. } if key == "user.today"
            )))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hook_names_the_session_and_the_name_is_automatic() {
    let env = Env::new(Script::new().text("fixed")).await;
    env.append_init_lua(
        r#"
rb.on("turn.complete", function(ctx)
  rb.session.set_title("Parsing the headers")
end)
"#,
    );
    let out = env.rb(&["run", "--output-format", "json", "fix it"]).await;
    assert_eq!(out.code, OK, "stderr: {}", out.stderr);
    let id = out.json()["session_id"].as_str().unwrap().to_string();
    let record = env.store().peek(&id).await.unwrap();
    assert_eq!(
        record.title,
        Some(SessionTitle::auto("Parsing the headers"))
    );
}
