//! `rustbucket send`: a note into an open session from outside, through the
//! daemon's `Inject` request.

use crate::harness::{Env, Holder, Reply, Script, Wire, per_dialect};
use serde_json::{Value, json};
use std::time::Duration;

fn configure(env: &Env, inject: Value) {
    env.append_user_init(&format!(
        "rb.opt.inject = {}",
        rb_engine::config::lua_value::lua_source(&inject)
    ));
}

/// An open session that has answered one message and is idle.
async fn idle_session(env: &Env) -> (Holder, String) {
    let (mut owner, id) = Holder::open(env, None).await;
    owner
        .send(json!({"SendMessage": {"session_id": id, "content": "hello"}}))
        .await;
    owner.until("TurnReady").await;
    assert_eq!(env.server.request_count(), 1);
    (owner, id)
}

per_dialect!(a_woken_session_opens_its_turn_with_the_note);

async fn a_woken_session_opens_its_turn_with_the_note(wire: Wire) {
    let env = Env::with_wire(
        Script::new().text("hi").text("I will look at the build."),
        wire,
    )
    .await;
    configure(&env, json!({ "wake_clients": ["ci"] }));
    let daemon = env.serve().await;
    let (mut owner, id) = idle_session(&env).await;

    let out = env
        .rb(&[
            "send",
            &id[..8],
            "--wake",
            "--as",
            "ci",
            "--kind",
            "build",
            "The main build failed in test_parse_headers.",
        ])
        .await;
    assert_eq!(out.code, Some(0), "stderr: {}", out.stderr);

    env.server.wait_for_requests(2).await;
    owner.until("TurnReady").await;
    let body = env.server.requests()[1].to_string();
    assert!(
        body.contains(r#"<reminder source=\"client:ci\" kind=\"build\">"#),
        "{body}"
    );
    assert!(body.contains("The main build failed in test_parse_headers."));
    // The note is stored: the transcript holds it as a note message.
    let saved = env.store().peek(&id).await.expect("load");
    // The session's first note is the runtime's skills note.
    let stored = saved
        .messages
        .iter()
        .filter(|m| m.role == rb_schema::transcript::Role::Note)
        .flat_map(|m| &m.content)
        .any(|block| {
            matches!(
                block,
                rb_schema::transcript::ContentBlock::Reminder { key, untrusted: true, .. }
                    if key == "client:ci.build"
            )
        });
    assert!(stored, "a note message holds the client's note");
    owner.leave().await;
    env.stop(daemon).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_not_on_the_allowlist_cannot_wake_a_session() {
    let env = Env::new(Script::new().text("hi").text("noted")).await;
    let daemon = env.serve().await;
    let (mut owner, id) = idle_session(&env).await;

    let out = env.rb(&["send", &id, "--wake", "deploy now"]).await;
    assert_ne!(out.code, Some(0));
    assert!(out.stderr.contains("inject.wake_clients"), "{}", out.stderr);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(env.server.request_count(), 1, "no turn started");

    // Without a wake the note waits for the owner's next message.
    let out = env.rb(&["send", &id, "the deploy finished"]).await;
    assert_eq!(out.code, Some(0), "stderr: {}", out.stderr);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(env.server.request_count(), 1, "still no turn");
    owner
        .send(json!({"SendMessage": {"session_id": id, "content": "anything new?"}}))
        .await;
    owner.until("TurnReady").await;
    let messages = env.server.requests()[1]["messages"]
        .as_array()
        .expect("messages")
        .clone();
    let last = messages.last().expect("a message");
    assert_eq!(last["role"], "user");
    assert!(
        last["content"]
            .as_str()
            .unwrap_or_default()
            .starts_with(r#"<reminder source="client:send" kind="message">"#),
        "{last}"
    );
    owner.leave().await;
    env.stop(daemon).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn send_to_a_session_that_is_not_open_says_so() {
    let env = Env::new(Script::new().text("hi")).await;
    let daemon = env.serve().await;
    let out = env.rb(&["send", "no-such-session", "hello"]).await;
    assert_ne!(out.code, Some(0));
    assert!(out.stderr.contains("no live session"), "{}", out.stderr);
    env.stop(daemon).await;
}

/// A note that arrives while a turn runs is not held for the owner's next
/// message: the turn's own next request carries it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_note_sent_during_a_turn_reaches_that_turns_next_request() {
    let env = Env::new(
        Script::new()
            .reply(Reply::After(
                Duration::from_millis(2500),
                Box::new(Reply::Tools(vec![(
                    "call_echo".into(),
                    "shell".into(),
                    json!({ "command": "echo hi" }),
                )])),
            ))
            .text("saw the note"),
    )
    .await;
    let daemon = env.serve().await;
    let (mut owner, id) = Holder::open_with(&env, None, json!({"dangerous": true})).await;
    owner
        .send(json!({"SetPermissionMode": {"session_id": id, "mode": "dangerous"}}))
        .await;
    owner.until("PermissionModeChanged").await;
    owner
        .send(json!({"SendMessage": {"session_id": id, "content": "run it"}}))
        .await;
    env.server.wait_for_requests(1).await;

    let out = env.rb(&["send", &id, "the cache was cleared"]).await;
    assert_eq!(out.code, Some(0), "stderr: {}", out.stderr);
    owner.until("TurnReady").await;

    let requests = env.server.requests();
    assert_eq!(requests.len(), 2, "the note started no turn of its own");
    let first = requests[0].to_string();
    assert!(!first.contains("the cache was cleared"), "{first}");
    let second = requests[1].to_string();
    assert!(
        second.contains(r#"<reminder source=\"client:send\" kind=\"message\">"#),
        "{second}"
    );
    assert!(second.contains("the cache was cleared"), "{second}");
    owner.leave().await;
    env.stop(daemon).await;
}
