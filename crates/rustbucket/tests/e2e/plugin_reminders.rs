//! The `reminders` plugin through the real binary: a note reaches the
//! provider in the dialect each kind speaks, a changed file and a nested
//! instruction file reach the model, and a run that has nothing to say sends
//! no note.

use crate::harness::{Env, Holder, Script, Wire, per_dialect};
use serde_json::json;
use std::time::Duration;

const QUIET: Duration = Duration::from_millis(300);

/// Send `text` and wait until the turn is over.
async fn turn(holder: &mut Holder, id: &str, text: &str) {
    holder
        .send(json!({ "SendMessage": { "session_id": id, "content": text } }))
        .await;
    loop {
        let (name, body) = holder
            .next(Duration::from_secs(30))
            .await
            .expect("the turn ends");
        assert!(
            !name.contains("Approval"),
            "a read asked for an approval: {name} {body}"
        );
        if name == "TurnReady" {
            return;
        }
    }
}

per_dialect!(a_mode_switch_reaches_the_model_as_a_note);

async fn a_mode_switch_reaches_the_model_as_a_note(wire: Wire) {
    let env = Env::with_wire(Script::new().text("planning"), wire).await;
    let _daemon = env.serve().await;
    let (mut holder, id) = Holder::open(&env, None).await;
    holder
        .send(json!({ "SetPermissionMode": { "session_id": id, "mode": "plan" } }))
        .await;
    holder.until("PermissionModeChanged").await;
    turn(&mut holder, &id, "go").await;

    let body = env.server.requests()[0].to_string();
    assert!(
        body.contains(r#"<reminder source=\"plugin:reminders\" kind=\"mode\">"#),
        "{body}"
    );
    assert!(
        body.contains("The permission mode is now plan. File writes other than the plan file"),
        "{body}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_with_nothing_to_say_sends_no_note() {
    let env = Env::new(Script::new().text("hello")).await;
    let out = env.rb(&["run", "--output-format", "json", "hi"]).await;
    assert_eq!(out.code, Some(0), "stderr: {}", out.stderr);
    let body = env.server.requests()[0].to_string();
    assert!(!body.contains(r#"<reminder source=\"plugin:"#), "{body}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_file_that_changed_after_the_model_read_it_is_named_in_the_next_request() {
    let env = Env::new(
        Script::new()
            .tool("c1", "read_file", json!({ "path": "notes.txt" }))
            .text("read")
            .text("again"),
    )
    .await;
    env.write_file("notes.txt", "one\n");
    let _daemon = env.serve().await;
    let (mut holder, id) = Holder::open(&env, None).await;
    holder.drain(QUIET).await;

    turn(&mut holder, &id, "read it").await;
    let quiet = env.server.requests()[1].to_string();
    assert!(!quiet.contains("changed on disk"), "{quiet}");

    env.write_file("notes.txt", "two\n");
    turn(&mut holder, &id, "go on").await;
    let body = env.server.requests()[2].to_string();
    assert!(
        body.contains(r#"<reminder source=\"plugin:reminders\" kind=\"files\">"#),
        "{body}"
    );
    assert!(
        body.contains(
            "notes.txt changed on disk after it was last read. Read it again before editing it."
        ),
        "{body}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_instruction_file_of_a_subdirectory_comes_with_the_first_read_there() {
    let env = Env::new(
        Script::new()
            .tool("c1", "read_file", json!({ "path": "sub/main.rs" }))
            .text("read it"),
    )
    .await;
    env.write_file("sub/AGENTS.md", "Format with tabs.\n");
    env.write_file("sub/main.rs", "fn main() {}\n");
    let out = env.rb(&["run", "--output-format", "json", "read it"]).await;
    assert_eq!(out.code, Some(0), "stderr: {}", out.stderr);

    let first = env.server.requests()[0].to_string();
    assert!(!first.contains("Format with tabs."), "{first}");
    let second = env.server.requests()[1].to_string();
    assert!(
        second.contains(r#"<reminder source=\"plugin:reminders\" kind=\"nested\">"#),
        "{second}"
    );
    assert!(second.contains("Concerns tool call"), "{second}");
    assert!(second.contains("Format with tabs."), "{second}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rewind_takes_the_mode_note_of_the_cut_turn_and_the_restored_mode_is_told() {
    let env = Env::new(Script::new().text("one").text("two").text("three")).await;
    let _daemon = env.serve().await;
    let (mut holder, id) = Holder::open(&env, None).await;
    turn(&mut holder, &id, "first").await;
    holder
        .send(json!({ "SetPermissionMode": { "session_id": id, "mode": "plan" } }))
        .await;
    holder.until("PermissionModeChanged").await;
    turn(&mut holder, &id, "second").await;
    let second = env.server.requests()[1].to_string();
    assert!(
        second.contains("The permission mode is now plan."),
        "{second}"
    );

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
    turn(&mut holder, &id, "third").await;

    // The note of the plan switch went with turn two. The switch back to the
    // mode the kept turns ran in is a switch like any other.
    let third = env.server.requests()[2].to_string();
    assert!(
        !third.contains("The permission mode is now plan."),
        "{third}"
    );
    assert!(
        third.contains(
            "The permission mode is now regular. Shell commands and file writes ask the user first."
        ),
        "{third}"
    );
}
