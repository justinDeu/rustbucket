//! A second client attaching to a session while a turn runs in it.

use crate::harness::{Env, Holder, Reply, Script, Wire, per_dialect};
use rb_schema::transcript::{ContentBlock, Role, TranscriptMessage};
use serde_json::{Value, json};
use std::time::Duration;

/// The text blocks of the assistant messages in a transcript.
fn assistant_texts(transcript: &Value) -> Vec<String> {
    let messages: Vec<TranscriptMessage> =
        serde_json::from_value(transcript.clone()).expect("a transcript");
    messages
        .into_iter()
        .filter(|m| m.role == Role::Assistant)
        .flat_map(|m| m.content)
        .filter_map(|b| match b {
            ContentBlock::Text { text } => Some(text),
            _ => None,
        })
        .collect()
}

per_dialect!(an_observer_attaching_mid_turn_gets_the_whole_turn_and_no_input);

async fn an_observer_attaching_mid_turn_gets_the_whole_turn_and_no_input(wire: Wire) {
    let env = Env::with_wire(
        Script::new().reply(Reply::After(
            Duration::from_millis(800),
            Box::new(Reply::Text("the slow answer".into())),
        )),
        wire,
    )
    .await;
    let _daemon = env.serve().await;
    let (mut owner, id) = Holder::open(&env, None).await;
    owner
        .send(json!({"SendMessage": {"session_id": id, "content": "take your time"}}))
        .await;
    env.server.wait_for_requests(1).await;

    let mut observer = Holder::connect(&env).await;
    observer
        .send(json!({"AttachSession": {"session_id": id}}))
        .await;
    let accepted = observer.until("AttachAccepted").await;

    assert_eq!(accepted["session_id"], id.as_str());
    assert_eq!(
        accepted["is_input_owner"], false,
        "the owner keeps the input"
    );
    assert_eq!(
        assistant_texts(&accepted["transcript"]),
        ["the slow answer"]
    );
    owner.until("TurnReady").await;

    // A message from the observer is refused, and reaches no model.
    observer
        .send(json!({"SendMessage": {"session_id": id, "content": "me too"}}))
        .await;
    observer.until("Error").await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(env.server.request_count(), 1);
}
