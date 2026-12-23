//! A session opened with the newest part of its transcript: the earlier
//! messages are asked for once, put in front, and their prompts join the
//! input history. A request that fails is asked again later, not never.

use super::earlier::{RETRY_AFTER, answer};
use super::tests::{TEST_BUILD, make_runtime_with_client};
use super::*;
use rb_client::link::{MemoryDaemon, memory_link};
use serde_json::json;

fn message(id: &str, role: &str, text: &str) -> serde_json::Value {
    json!({"id": id, "role": role, "content": [{"type": "text", "text": text}], "created_at": 0})
}

fn event(value: serde_json::Value) -> ServerEvent {
    serde_json::from_value(value).expect("event")
}

fn page() -> ServerEvent {
    event(json!({"TranscriptPage": {
        "session_id": "s-1",
        "before": "m2",
        "messages": [message("m0", "User", "first prompt"), message("m1", "Assistant", "ok")],
        "earlier": 0,
    }}))
}

async fn next_request(daemon: &mut MemoryDaemon) -> Option<(u64, ClientRequest)> {
    tokio::time::timeout(Duration::from_millis(200), daemon.next_request())
        .await
        .ok()
        .flatten()
}

/// A runtime on a session whose transcript holds its last two messages.
async fn opened() -> (TuiRuntime, MemoryDaemon) {
    let (link, daemon) = memory_link(TEST_BUILD);
    let mut runtime = make_runtime_with_client(link);
    runtime
        .handle_server_event(event(json!({"SessionOpened": {
            "session_id": "s-1",
            "messages": [message("m2", "User", "third prompt"), message("m3", "Assistant", "ok")],
            "earlier": 2,
            "permission_mode": "regular",
            "usage_total": {"input_tokens": 0, "output_tokens": 0},
            "last_context_tokens": 0,
        }})))
        .await
        .unwrap();
    runtime
        .surface
        .input
        .history
        .load_from_transcript(&runtime.snapshot.transcript.messages);
    (runtime, daemon)
}

/// What the panel does at every frame while the top is on screen.
async fn ask(runtime: &mut TuiRuntime) {
    runtime
        .lua
        .registries
        .effects
        .push(crate::lua::UiEffect::LoadEarlier);
    runtime.pump_ui_effects().await.unwrap();
}

/// Feed the reply of the request in flight to the runtime, as the loop does.
async fn take_answer(runtime: &mut TuiRuntime) {
    let reply = answer(&mut runtime.lua_ui.earlier.reply).await;
    runtime.earlier_answered(reply).await.unwrap();
}

fn asked_before(request: &ClientRequest) -> &str {
    match request {
        ClientRequest::LoadTranscript {
            session_id,
            before,
            max_bytes: None,
        } if session_id == "s-1" => before,
        other => panic!("expected LoadTranscript, got {other:?}"),
    }
}

#[tokio::test]
async fn a_search_pages_in_the_earlier_messages_once_with_their_prompts() {
    let (mut runtime, mut daemon) = opened().await;
    // A search wants the whole conversation. Asking again before the answer
    // sends nothing more.
    runtime.surface.search_query = Some("first".into());
    for _ in 0..3 {
        runtime.recompute_search_matches();
        runtime.pump_ui_effects().await.unwrap();
    }
    let (id, request) = next_request(&mut daemon).await.expect("a request");
    assert_eq!(asked_before(&request), "m2");
    assert!(next_request(&mut daemon).await.is_none(), "asked once");

    daemon.reply(id, vec![page()]);
    take_answer(&mut runtime).await;
    let ids: Vec<_> = runtime
        .snapshot
        .transcript
        .messages
        .iter()
        .map(|m| m.id.as_str())
        .collect();
    assert_eq!(ids, ["m0", "m1", "m2", "m3"]);
    assert_eq!(runtime.snapshot.transcript.earlier, 0);
    runtime.recompute_search_matches();
    assert_eq!(runtime.surface.search_matches, [0]);
    // Nothing comes before the first message now.
    ask(&mut runtime).await;
    assert!(next_request(&mut daemon).await.is_none());

    let history = &mut runtime.surface.input.history;
    assert_eq!(history.navigate_older(""), Some("third prompt"));
    assert_eq!(history.navigate_older(""), Some("first prompt"));
    assert_eq!(history.navigate_older(""), None);
}

/// The daemon refuses the request (a handoff fences every request): the
/// transcript gets no error line, the panel's asking at every frame sends
/// nothing, and once the retry is due the request goes again.
#[tokio::test]
async fn a_refused_request_is_asked_again_after_a_pause() {
    let (mut runtime, mut daemon) = opened().await;
    ask(&mut runtime).await;
    let (id, _) = next_request(&mut daemon).await.expect("a request");
    daemon.reply(
        id,
        vec![ServerEvent::Error {
            message: "the daemon is handing off".into(),
            code: None,
        }],
    );
    take_answer(&mut runtime).await;
    assert_eq!(
        runtime.snapshot.transcript.messages.len(),
        2,
        "no error line"
    );
    ask(&mut runtime).await;
    assert!(
        next_request(&mut daemon).await.is_none(),
        "not at every frame"
    );

    let due = runtime.lua_ui.next_wake().expect("a wake for the retry");
    assert!(due <= Instant::now() + RETRY_AFTER);
    assert!(runtime.lua_ui.earlier.tick(due), "the retry draws a frame");
    ask(&mut runtime).await;
    let (id, request) = next_request(&mut daemon).await.expect("asked again");
    assert_eq!(asked_before(&request), "m2");
    daemon.reply(id, vec![page()]);
    take_answer(&mut runtime).await;
    assert_eq!(runtime.snapshot.transcript.earlier, 0);
}

/// The link goes before the daemon answers. The reconnect answers with
/// `Subscribed`, replayed: the ask starts over and goes on the new link.
#[tokio::test]
async fn a_request_lost_with_its_link_is_asked_again() {
    let (mut runtime, mut daemon) = opened().await;
    ask(&mut runtime).await;
    next_request(&mut daemon).await.expect("a request");
    daemon.hang_up();
    take_answer(&mut runtime).await;
    assert!(runtime.lua_ui.earlier.retry_at().is_some());

    let (link, mut successor) = memory_link(TEST_BUILD);
    runtime.client = Box::new(link);
    runtime
        .handle_server_event(event(json!({"Subscribed": {
            "session_id": "s-1",
            "is_input_owner": true,
            "replayed": true,
            "last_seq": 9,
        }})))
        .await
        .unwrap();
    ask(&mut runtime).await;
    let (_, request) = next_request(&mut successor).await.expect("asked again");
    assert_eq!(asked_before(&request), "m2");
}

/// A page the reducer drops (it does not end where the transcript begins)
/// leaves the same first message: it is not asked for again at every frame,
/// each a read of the whole log while a turn runs.
#[tokio::test]
async fn a_dropped_page_is_not_asked_for_again() {
    let (mut runtime, mut daemon) = opened().await;
    ask(&mut runtime).await;
    let (id, _) = next_request(&mut daemon).await.expect("a request");
    let stale = event(json!({"TranscriptPage": {
        "session_id": "s-1",
        "before": "gone",
        "messages": [message("x", "User", "stale")],
        "earlier": 0,
    }}));
    daemon.reply(id, vec![stale]);
    take_answer(&mut runtime).await;
    assert_eq!(
        runtime.snapshot.transcript.earlier, 2,
        "the page was dropped"
    );
    for _ in 0..3 {
        ask(&mut runtime).await;
    }
    assert!(next_request(&mut daemon).await.is_none(), "asked once");
}

/// The match the user is on stays the current one when earlier messages
/// bring matches in front of it.
#[tokio::test]
async fn the_current_match_stays_when_a_page_adds_matches_before_it() {
    let (mut runtime, mut daemon) = opened().await;
    runtime.surface.search_query = Some("prompt".into());
    runtime.recompute_search_matches();
    assert_eq!(runtime.surface.search_matches, [0]);
    runtime.surface.current_match_idx = Some(0);
    runtime.pump_ui_effects().await.unwrap();
    let (id, _) = next_request(&mut daemon).await.expect("a request");
    daemon.reply(id, vec![page()]);
    take_answer(&mut runtime).await;
    assert_eq!(runtime.surface.search_matches, [0, 2]);
    assert_eq!(runtime.surface.current_match_idx, Some(1), "still on m2");
}

#[test]
fn prompts_paged_in_go_before_the_history_and_keep_its_place() {
    let user = |text: &str| rb_ipc::TranscriptMessage::user_text(text);
    let mut history = crate::state::InputHistory::default();
    history.load_from_transcript(&[user("three"), user("four")]);
    assert_eq!(history.navigate_older("draft"), Some("four"));
    history.prepend_from_transcript(&[user("one"), user("two"), user("three")]);
    // Still on "four"; the older prompts follow it, the repeated one once.
    assert_eq!(history.navigate_older(""), Some("three"));
    assert_eq!(history.navigate_older(""), Some("two"));
    assert_eq!(history.navigate_older(""), Some("one"));
    assert_eq!(history.navigate_older(""), None);
}
