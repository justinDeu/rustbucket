//! Rewind and fork through the real binary: the daemon cuts a session back
//! and the next request to the model carries what stayed, and
//! `rustbucket run --fork` runs in a copy.

use crate::harness::{Env, Holder, Script};
use serde_json::{Value, json};

const OK: Option<i32> = Some(0);
const USAGE: Option<i32> = Some(2);

/// The text of every message with `role` in a chat request body.
fn texts(request: &Value, role: &str) -> Vec<String> {
    request["messages"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .filter(|m| m["role"] == role)
        .filter_map(|m| m["content"].as_str().map(str::to_string))
        .collect()
}

/// These scenarios count the messages and texts of a session. The `mode`
/// module of `reminders` adds a note for each switch of the permission mode,
/// which `plugin_reminders` covers, and the skills of the `rustbucket`
/// component put a skills note in the first turn, which its specs cover, so
/// both are off here.
fn without_notes(env: &Env) {
    env.append_user_init("rb.opt.reminders.mode = false");
    env.append_user_init("rb.opt.rustbucket = { enabled = false }");
}

async fn say(holder: &mut Holder, id: &str, text: &str) {
    holder
        .send(json!({"SendMessage": {"session_id": id, "content": text}}))
        .await;
    holder.until("TurnReady").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rewound_session_sends_the_turns_that_stayed_and_resumes_the_same_way() {
    let env = Env::new(
        Script::new()
            .text("answer one")
            .text("answer two")
            .text("answer three")
            .text("answer four"),
    )
    .await;
    without_notes(&env);
    let _daemon = env.serve().await;
    let (mut holder, id) = Holder::open(&env, None).await;

    say(&mut holder, &id, "one").await;
    // Turn two runs in another mode, so the rewind has one to put back.
    holder
        .send(json!({"SetPermissionMode": {"session_id": id, "mode": "plan"}}))
        .await;
    holder.until("PermissionModeChanged").await;
    say(&mut holder, &id, "two").await;

    holder.send(json!({"ListTurns": {"session_id": id}})).await;
    let list = holder.until("TurnList").await;
    let turns = list["turns"].as_array().unwrap();
    assert_eq!(turns.len(), 2);
    assert_eq!(turns[1]["preview"], "two");
    holder
        .send(json!({"RewindSession": {
            "session_id": id,
            "message_id": turns[1]["message_id"],
            "expected_revision": list["revision"],
        }}))
        .await;
    let rewound = holder.until("SessionRewound").await;
    assert_eq!(rewound["messages"].as_array().unwrap().len(), 2);
    assert_eq!(rewound["removed_messages"], 2);
    assert_eq!(
        rewound["permission_mode"], "regular",
        "turn one ran in regular mode"
    );

    say(&mut holder, &id, "three").await;
    let requests = env.server.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(texts(&requests[2], "user"), ["one", "three"]);
    assert_eq!(texts(&requests[2], "assistant"), ["answer one"]);

    // A resume replays the rewound path: no turn two.
    holder
        .send(json!({"CloseSession": {"session_id": id}}))
        .await;
    holder.until("SessionClosed").await;
    let out = env
        .rb(&["run", "--resume", &id, "--output-format", "json", "four"])
        .await;
    assert_eq!(out.code, OK, "stderr: {}", out.stderr);
    let requests = env.server.requests();
    assert_eq!(
        texts(&requests[3], "user"),
        ["one", "three", "four"],
        "the resumed session never saw turn two"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rewind_during_a_turn_is_refused_with_a_typed_reason() {
    let env = Env::new(Script::new().reply(crate::harness::Reply::After(
        std::time::Duration::from_millis(800),
        Box::new(crate::harness::Reply::Text("slow".into())),
    )))
    .await;
    let _daemon = env.serve().await;
    let (mut holder, id) = Holder::open(&env, None).await;
    holder
        .send(json!({"SendMessage": {"session_id": id, "content": "go"}}))
        .await;
    env.server.wait_for_requests(1).await;

    holder
        .send(json!({"RewindSession": {
            "session_id": id,
            "message_id": "whatever",
            "expected_revision": 0,
        }}))
        .await;
    let refused = holder.until("HistoryRefused").await;
    assert_eq!(refused["op"], "rewind");
    assert_eq!(refused["reason"], "turn_running");
    holder.until("TurnReady").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_fork_runs_in_a_copy_and_leaves_the_original_alone() {
    let env = Env::new(Script::new().text("noted: 42").text("you said 42")).await;
    without_notes(&env);
    let first = env
        .rb(&["run", "--output-format", "json", "remember 42"])
        .await;
    assert_eq!(first.code, OK, "stderr: {}", first.stderr);
    let id = first.json()["session_id"].as_str().unwrap().to_string();
    let before = std::fs::read(env.store().log_path(&id)).unwrap();

    let second = env
        .rb(&[
            "run",
            "--resume",
            &id,
            "--fork",
            "--output-format",
            "json",
            "what did I say?",
        ])
        .await;

    assert_eq!(second.code, OK, "stderr: {}", second.stderr);
    let result = second.json();
    let fork_id = result["session_id"].as_str().unwrap();
    assert_ne!(fork_id, id, "the run is in a new session");
    assert_eq!(result["result"], "you said 42");
    // The model read the original's turns.
    let requests = env.server.requests();
    assert!(texts(&requests[1], "user").contains(&"remember 42".to_string()));
    assert_eq!(
        texts(&requests[1], "user").last().unwrap(),
        "what did I say?"
    );

    assert_eq!(
        std::fs::read(env.store().log_path(&id)).unwrap(),
        before,
        "the original is byte for byte what it was"
    );
    let fork = env.store().peek(fork_id).await.unwrap();
    assert_eq!(fork.messages.len(), 4);
    assert_eq!(fork.lineage.unwrap().parent_session_id, id);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_fork_needs_a_session_to_fork() {
    let env = Env::new(Script::new().text("unused")).await;
    let out = env.rb(&["run", "--fork", "hi"]).await;
    assert_eq!(out.code, USAGE, "stderr: {}", out.stderr);
    assert!(out.stderr.contains("--resume"), "{}", out.stderr);
    assert_eq!(env.server.request_count(), 0);
}

/// The turns of `id`, as a client lists them before it cuts.
async fn list_turns(holder: &mut Holder, id: &str) -> Value {
    holder.send(json!({"ListTurns": {"session_id": id}})).await;
    holder.until("TurnList").await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_fork_through_the_daemon_copies_the_turns_before_the_cut_and_leaves_the_source() {
    let env = Env::new(
        Script::new()
            .text("answer one")
            .text("answer two")
            .text("answer three"),
    )
    .await;
    without_notes(&env);
    let daemon = env.serve().await;
    let (mut holder, id) = Holder::open(&env, None).await;
    say(&mut holder, &id, "one").await;
    say(&mut holder, &id, "two").await;
    let list = list_turns(&mut holder, &id).await;
    let turns = list["turns"].as_array().unwrap();
    let before = std::fs::read(env.store().log_path(&id)).unwrap();

    holder
        .send(json!({"ForkSession": {
            "session_id": id,
            "message_id": turns[1]["message_id"],
            "expected_revision": list["revision"],
        }}))
        .await;
    let forked = holder.until("SessionForked").await;

    assert_eq!(forked["source_session_id"], id.as_str());
    assert_eq!(forked["message_count"], 2, "turn one only");
    let fork_id = forked["session_id"].as_str().unwrap().to_string();
    assert_ne!(fork_id, id);
    assert_eq!(
        std::fs::read(env.store().log_path(&id)).unwrap(),
        before,
        "the source is byte for byte what it was"
    );
    let fork = env.store().peek(&fork_id).await.unwrap();
    assert_eq!(fork.lineage.unwrap().parent_session_id, id);

    // The fork opens and goes on from turn one, on its own.
    let (mut second, opened) = Holder::open(&env, Some(&fork_id)).await;
    assert_eq!(opened, fork_id);
    say(&mut second, &fork_id, "three").await;
    let requests = env.server.requests();
    assert_eq!(texts(&requests[2], "user"), ["one", "three"]);
    assert_eq!(texts(&requests[2], "assistant"), ["answer one"]);
    assert_eq!(
        std::fs::read(env.store().log_path(&id)).unwrap(),
        before,
        "a turn in the fork writes nothing to the source"
    );

    // Restart with neither session live. Both directions must resolve to
    // the original fork point, even though the fork now has two turns.
    env.stop_with_clients(daemon).await;
    let _restarted = env.serve().await;
    for (session, other, relation) in [(&id, &fork_id, "fork"), (&fork_id, &id, "source")] {
        let (mut resumed, opened) = Holder::open(&env, Some(session)).await;
        assert_eq!(&opened, session);
        let list = list_turns(&mut resumed, session).await;
        assert_eq!(list["turns"][0]["message_id"], turns[0]["message_id"]);
        assert_eq!(list["branches"][0]["session_id"], other.as_str());
        assert_eq!(list["branches"][0]["after_turn"], 1);
        assert_eq!(list["branches"][0]["relation"], relation);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_fork_without_a_cut_copies_the_whole_conversation() {
    let env = Env::new(Script::new().text("answer one").text("answer two")).await;
    without_notes(&env);
    let _daemon = env.serve().await;
    let (mut holder, id) = Holder::open(&env, None).await;
    say(&mut holder, &id, "one").await;

    holder
        .send(json!({"ForkSession": {"session_id": id}}))
        .await;
    let forked = holder.until("SessionForked").await;

    assert_eq!(forked["message_count"], 2);
    let fork = env
        .store()
        .load(forked["session_id"].as_str().unwrap())
        .await
        .unwrap();
    assert_eq!(fork.messages.len(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cut_chosen_from_an_old_list_is_refused_as_stale() {
    let env = Env::new(Script::new().text("answer one").text("answer two")).await;
    let _daemon = env.serve().await;
    let (mut holder, id) = Holder::open(&env, None).await;
    say(&mut holder, &id, "one").await;
    let list = list_turns(&mut holder, &id).await;
    let message_id = list["turns"][0]["message_id"].clone();
    // Another turn lands after the client listed.
    say(&mut holder, &id, "two").await;
    let before = std::fs::read(env.store().log_path(&id)).unwrap();

    for (request, op) in [
        (
            json!({"RewindSession": {
                "session_id": id,
                "message_id": message_id,
                "expected_revision": list["revision"],
            }}),
            "rewind",
        ),
        (
            json!({"ForkSession": {
                "session_id": id,
                "message_id": message_id,
                "expected_revision": list["revision"],
            }}),
            "fork",
        ),
    ] {
        holder.send(request).await;
        let refused = holder.until("HistoryRefused").await;
        assert_eq!(refused["op"], op);
        assert_eq!(refused["reason"], "stale_revision", "{refused}");
    }
    assert_eq!(
        std::fs::read(env.store().log_path(&id)).unwrap(),
        before,
        "a refusal changes nothing"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rewind_is_refused_while_an_approval_waits() {
    let env = Env::new(
        Script::new()
            .tool("call_shell", "shell", json!({ "command": "echo hi" }))
            .text("understood"),
    )
    .await;
    let _daemon = env.serve().await;
    let (mut holder, id) = Holder::open(&env, None).await;
    holder
        .send(json!({"SendMessage": {"session_id": id, "content": "run it"}}))
        .await;
    let asked = holder.until("BatchApprovalRequested").await;

    holder
        .send(json!({"RewindSession": {
            "session_id": id,
            "message_id": "whatever",
            "expected_revision": 0,
        }}))
        .await;
    let refused = holder.until("HistoryRefused").await;
    assert_eq!(refused["op"], "rewind");
    assert_eq!(refused["reason"], "approval_pending");

    // The card is still answerable and the turn ends normally.
    let approval_id = asked["items"][0]["approval_id"].as_str().unwrap();
    holder
        .send(json!({"BatchApprovalResponse": {
            "session_id": id,
            "decisions": {approval_id: {"approved": false}},
        }}))
        .await;
    holder.until("TurnReady").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rewind_is_refused_while_a_background_job_runs() {
    let env = Env::new(
        Script::new()
            .tool(
                "call_job",
                "shell",
                json!({ "command": "sleep 30", "run_in_background": true }),
            )
            .text("started it"),
    )
    .await;
    without_notes(&env);
    let _daemon = env.serve().await;
    let (mut holder, id) = Holder::open_with(&env, None, json!({"dangerous": true})).await;
    holder
        .send(json!({"SetPermissionMode": {"session_id": id, "mode": "dangerous"}}))
        .await;
    holder.until("PermissionModeChanged").await;
    say(&mut holder, &id, "start a server").await;
    let list = list_turns(&mut holder, &id).await;

    holder
        .send(json!({"RewindSession": {
            "session_id": id,
            "message_id": list["turns"][0]["message_id"],
            "expected_revision": list["revision"],
        }}))
        .await;
    let refused = holder.until("HistoryRefused").await;
    assert_eq!(refused["op"], "rewind");
    assert_eq!(refused["reason"], "work_running", "{refused}");
    let record = env.store().peek(&id).await.expect("load the session");
    assert_eq!(record.messages.len(), 4, "the session is as it was");

    // Closing the session ends the job.
    holder
        .send(json!({"CloseSession": {"session_id": id}}))
        .await;
    holder.until("SessionClosed").await;
}
