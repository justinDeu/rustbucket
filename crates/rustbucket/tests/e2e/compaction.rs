//! Automatic compaction through the real binary: a small context window, a
//! conversation that outgrows it, and a fact stated early that the model can
//! still answer from afterwards.
//!
//! The window comes from the served-model cache in the data dir, which the
//! daemon reads at startup, so the scenario needs no real model list. The
//! Responses wire is left out: its fake model list names a 100k window and
//! replaces the cache at session open.

use crate::harness::{Env, Holder, Reply, Script, Wire};
use rb_schema::transcript::{ContentBlock, Role};
use serde_json::{Value, json};

const FACT: &str = "zebra-42";

/// A window one long message can pass the threshold of. The model reports
/// tiny usage, so the estimate is the unanswered message alone. The summary
/// request shares the window, so it has to leave the summarizer room for the
/// turns it reads: the usable part is three quarters of it (18k tokens) and
/// the threshold 85% of that (15.3k).
const WINDOW: u32 = 24_000;

/// The summarizer's request is the only one that carries its system prompt.
fn is_summary_request(body: &Value) -> bool {
    body.to_string()
        .contains("handoff summary of a coding session")
}

/// An installation whose model has a small window and keeps almost nothing
/// verbatim, with a model that writes a summary from what it is shown and
/// answers the question only if the fact is somewhere in its request.
async fn small_window_env(wire: Wire) -> Env {
    let env = Env::with_wire(
        Script::with(|_, body| {
            let text = body.to_string();
            if is_summary_request(body) {
                if text.contains(FACT) {
                    Reply::Text(format!("## Goal\n- the deploy key is {FACT}\n"))
                } else {
                    Reply::Text("## Goal\n- nothing was said\n".into())
                }
            } else if text.contains("what is the deploy key") {
                if text.contains(FACT) {
                    Reply::Text(format!("The deploy key is {FACT}."))
                } else {
                    Reply::Text("I do not know the key.".into())
                }
            } else {
                Reply::Text("noted".into())
            }
        }),
        wire,
    )
    .await;
    std::fs::write(
        env.data_dir.join("codex_models.json"),
        json!({"fake": [{"slug": "fake-1", "context_window": WINDOW}]}).to_string(),
    )
    .expect("write the served-model cache");
    env.append_user_init("rb.opt.compaction = { keep_recent_tokens = 100 }");
    env
}

async fn say(holder: &mut Holder, id: &str, text: &str) -> Vec<(String, Value)> {
    holder
        .send(json!({"SendMessage": {"session_id": id, "content": text}}))
        .await;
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

fn names(events: &[(String, Value)]) -> Vec<&str> {
    events.iter().map(|(name, _)| name.as_str()).collect()
}

async fn a_long_conversation_compacts_on_its_own_and_the_fact_survives(wire: Wire) {
    let env = small_window_env(wire).await;
    let _daemon = env.serve().await;
    let (mut holder, id) = Holder::open(&env, None).await;

    let events = say(
        &mut holder,
        &id,
        &format!("Remember: the deploy key is {FACT}."),
    )
    .await;
    assert!(!names(&events).contains(&"CompactionStarted"));
    say(&mut holder, &id, "Let us talk about something else.").await;
    assert_eq!(env.server.request_count(), 2, "nothing compacted yet");

    // One long message takes the next request past the threshold.
    let padding = "lorem ipsum dolor sit amet ".repeat(2_520);
    let events = say(&mut holder, &id, &padding).await;
    let seen = names(&events);
    assert!(seen.contains(&"CompactionStarted"), "{seen:?}");
    let finished = events
        .iter()
        .find(|(name, _)| name == "CompactionFinished")
        .expect("the compaction finished");
    assert_eq!(finished.1["trigger"], "auto");
    // The summary request, then the request it made room for.
    assert_eq!(env.server.request_count(), 4);
    let requests = env.server.requests();
    assert!(is_summary_request(&requests[2]));
    let after = requests[3].to_string();
    assert!(after.contains(FACT), "the summary carries the fact");
    assert!(
        !after.contains("Remember: the deploy key"),
        "the turn that stated it went into the summary"
    );

    let events = say(&mut holder, &id, "what is the deploy key?").await;
    assert!(
        !names(&events).contains(&"CompactionStarted"),
        "the boundary holds: no second compaction"
    );
    let requests = env.server.requests();
    assert_eq!(requests.len(), 5);
    assert!(requests[4].to_string().contains(FACT));

    let record = env.store().peek(&id).await.expect("load the session");
    let boundaries = record
        .messages
        .iter()
        .filter(|m| m.role == Role::System)
        .filter(|m| {
            m.content
                .iter()
                .any(|block| matches!(block, ContentBlock::Compaction { .. }))
        })
        .count();
    assert_eq!(boundaries, 1, "one boundary in the stored session");
    let answer = record
        .messages
        .iter()
        .rev()
        .find(|m| m.role == Role::Assistant)
        .and_then(|m| {
            m.content.iter().find_map(|block| match block {
                ContentBlock::Text { text } => Some(text.clone()),
                _ => None,
            })
        })
        .expect("an answer");
    assert_eq!(answer, format!("The deploy key is {FACT}."));
    // The session keeps its whole history: the first turn is still stored.
    assert!(
        record.messages.iter().any(|m| m.role == Role::User
            && m.content.iter().any(|block| matches!(
                block,
                ContentBlock::Text { text } if text.contains("Remember: the deploy key")
            ))),
        "compaction never rewrites the log"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_long_conversation_compacts_on_chat_completions() {
    a_long_conversation_compacts_on_its_own_and_the_fact_survives(Wire::OpenAiChat).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_long_conversation_compacts_on_anthropic_messages() {
    a_long_conversation_compacts_on_its_own_and_the_fact_survives(Wire::AnthropicMessages).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_conversation_under_the_threshold_never_compacts() {
    let env = small_window_env(Wire::OpenAiChat).await;
    let _daemon = env.serve().await;
    let (mut holder, id) = Holder::open(&env, None).await;

    for text in ["one", "two", "three"] {
        let events = say(&mut holder, &id, text).await;
        assert!(!names(&events).contains(&"CompactionStarted"), "{text}");
    }
    assert_eq!(env.server.request_count(), 3, "one request per turn");
}
