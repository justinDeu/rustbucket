//! Steering: input the user sends while a turn runs (`SubmitInput`), the
//! session's queue, and the turns it starts. Every test drives the engine's
//! own entry points against a scripted provider and the real shell tool.

use super::*;
use crate::testing::{
    FnProvider, HookScript, RecordingHooks, TestSession, fake_config, test_session,
    test_session_with_hooks, text, tool_calls, wait_for_file,
};
use crate::turns::Submission;
use rb_ipc::{Admission, Delivery, QueuedInput, ServerMessage};
use rb_providers::ProviderMessage;
use serde_json::json;
use tokio::sync::mpsc::UnboundedReceiver;

fn submission(text: &str, delivery: Delivery, id: &str) -> Submission {
    Submission {
        content: text.to_string(),
        mentions: Vec::new(),
        images: Vec::new(),
        delivery,
        client_msg_id: id.to_string(),
    }
}

async fn submit(s: &TestSession, text: &str, delivery: Delivery, id: &str) -> ServerEvent {
    s.app
        .submit_input(&s.id, "tui", submission(text, delivery, id))
        .await
        .expect("admitted")
}

fn outcome(event: &ServerEvent) -> Admission {
    match event {
        ServerEvent::InputAdmitted { outcome, .. } => *outcome,
        other => panic!("not an admission: {other:?}"),
    }
}

/// A listener on the session's bus: every event it sends, in order.
struct Listener {
    rx: UnboundedReceiver<Arc<ServerMessage>>,
    /// Events `until_turns_ready` read and `events` has not handed out.
    backlog: Vec<ServerEvent>,
}

impl Listener {
    async fn on(s: &TestSession) -> Self {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        s.app.get_bus(&s.id).await.expect("bus").attach(tx);
        Self {
            rx,
            backlog: Vec::new(),
        }
    }

    /// Every event not handed out yet, in order.
    fn events(&mut self) -> Vec<ServerEvent> {
        let mut events = std::mem::take(&mut self.backlog);
        while let Ok(message) = self.rx.try_recv() {
            events.extend(message.to_server_events());
        }
        events
    }

    /// Read up to the `turns`th `TurnReady` from now on; `events` hands out
    /// what was read. The runner frees the session's slot before it sends
    /// `TurnReady`, so a poll of the slot can report idle while the last
    /// turn's events are still on their way. Waiting for the count of
    /// `TurnReady` events a test expects does not depend on timing.
    async fn until_turns_ready(&mut self, turns: usize) {
        let mut ready = 0;
        while ready < turns {
            let message = tokio::time::timeout(Duration::from_secs(30), self.rx.recv())
                .await
                .unwrap_or_else(|_| {
                    panic!("only {ready} of {turns} turns ended: {:?}", self.backlog)
                })
                .expect("the bus closed");
            for event in message.to_server_events() {
                ready += usize::from(matches!(event, ServerEvent::TurnReady { .. }));
                self.backlog.push(event);
            }
        }
    }
}

/// A shell command that says it started, then waits for the gate to open.
fn gated(started: &std::path::Path, gate: &std::path::Path) -> String {
    format!(
        "touch {}; until [ -e {} ]; do sleep 0.02; done; echo through",
        started.display(),
        gate.display()
    )
}

fn scratch() -> std::path::PathBuf {
    crate::testing::scratch_dir()
}

fn user_texts(messages: &[ProviderMessage]) -> Vec<String> {
    messages
        .iter()
        .filter(|m| m.role == Role::User)
        .flat_map(|m| m.content.iter())
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

fn roles(messages: &[TranscriptMessage]) -> Vec<Role> {
    messages.iter().map(|m| m.role).collect()
}

/// Every tool call has one result right behind its message.
fn assert_answered(messages: &[ProviderMessage]) {
    for (at, message) in messages.iter().enumerate() {
        if message.role != Role::Assistant {
            continue;
        }
        let results: Vec<&str> = messages[at + 1..]
            .iter()
            .take_while(|m| m.role == Role::Tool)
            .flat_map(|m| m.content.iter())
            .filter_map(|block| match block {
                ContentBlock::ToolResult { tool_use_id, .. } => Some(tool_use_id.as_str()),
                _ => None,
            })
            .collect();
        for block in &message.content {
            if let ContentBlock::ToolUse { id, .. } = block {
                assert_eq!(
                    results.iter().filter(|r| *r == id).count(),
                    1,
                    "tool call {id} needs exactly one result right after its message"
                );
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_steer_sent_during_a_tool_batch_arrives_after_both_results_and_before_the_next_request() {
    let dir = scratch();
    let (started, gate) = (dir.join("started"), dir.join("gate"));
    let command = gated(&started, &gate);
    let (provider, requests) = FnProvider::new(move |n, _| match n {
        0 => tool_calls(&[
            ("c1", "shell", json!({ "command": command })),
            ("c2", "shell", json!({ "command": "echo two" })),
        ]),
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "dangerous", "").await;
    let mut events = Listener::on(&s).await;

    let first = submit(&s, "run both", Delivery::Steer, "m1").await;
    assert_eq!(outcome(&first), Admission::Started);
    wait_for_file(&started).await;

    // The first call runs now. The steer joins the turn, not a new one.
    let steer = submit(&s, "and use tabs", Delivery::Steer, "m2").await;
    assert_eq!(outcome(&steer), Admission::Pending);
    let waiting = s.app.queued_inputs(&s.id);
    assert_eq!(waiting.len(), 1);
    assert_eq!(waiting[0].client_msg_id, "m2");
    assert_eq!(waiting[0].delivery, Delivery::Steer);
    assert_eq!(requests.lock().unwrap().len(), 1, "no request goes out yet");

    std::fs::write(&gate, "").unwrap();
    events.until_turns_ready(1).await;

    let requests = requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 2, "one turn, two requests");
    let second = &requests[1].messages;
    // Both results, then the user's words, in the request that follows them.
    let last_result = second
        .iter()
        .rposition(|m| m.role == Role::Tool)
        .expect("results");
    let steer_at = second
        .iter()
        .position(|m| {
            m.role == Role::User
                && m.content
                    .iter()
                    .any(|b| matches!(b, ContentBlock::Text { text } if text == "and use tabs"))
        })
        .expect("the steer is in the request");
    assert!(steer_at > last_result, "the steer follows every result");
    for id in ["c1", "c2"] {
        let answered = second.iter().take(steer_at).any(|m| {
            m.content.iter().any(
                |b| matches!(b, ContentBlock::ToolResult { tool_use_id, .. } if tool_use_id == id),
            )
        });
        assert!(answered, "{id} is answered before the steer");
    }
    assert!(
        second[steer_at + 1..].iter().all(|m| m.role == Role::Note),
        "nothing but notes follows the steer"
    );
    assert_answered(second);
    // The first request did not carry it.
    assert_eq!(user_texts(&requests[0].messages), ["run both"]);

    // The transcript holds it where the request had it: a plain user
    // message, once.
    let transcript = s.handle.lock().await;
    let steers = transcript
        .messages
        .iter()
        .filter(|m| m.role == Role::User)
        .count();
    assert_eq!(steers, 2);
    assert_eq!(transcript.owner_intent().count(), 2);
    assert!(
        transcript
            .owner_intent()
            .any(|input| input.text == "and use tabs")
    );
    drop(transcript);
    let restored = s.app.store.load(&s.id).await.unwrap();
    assert_eq!(restored.owner_intent().count(), 2);

    // The clients heard that it was delivered into the running turn and
    // that nothing waits any more.
    let events = events.events();
    let delivered: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            ServerEvent::InputDelivered {
                client_msg_id,
                starts_turn,
                ..
            } => Some((client_msg_id.as_str(), *starts_turn)),
            _ => None,
        })
        .collect();
    // The first message started the turn, the second joined it.
    assert_eq!(delivered, [("m1", true), ("m2", false)]);
    let last_queue = events
        .iter()
        .rev()
        .find_map(|e| match e {
            ServerEvent::InputQueue { items, .. } => Some(items.clone()),
            _ => None,
        })
        .expect("a queue snapshot");
    assert!(last_queue.is_empty());
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, ServerEvent::TurnReady { .. }))
            .count(),
        1
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queued_messages_start_one_turn_each_in_the_order_they_were_admitted() {
    let dir = scratch();
    let (started, gate) = (dir.join("started"), dir.join("gate"));
    let command = gated(&started, &gate);
    let (provider, requests) = FnProvider::new(move |n, _| match n {
        0 => tool_calls(&[("c1", "shell", json!({ "command": command }))]),
        _ => text("ok"),
    });
    let s = test_session(fake_config(), provider, "dangerous", "").await;
    let mut events = Listener::on(&s).await;

    submit(&s, "first", Delivery::Steer, "m1").await;
    wait_for_file(&started).await;
    assert_eq!(
        outcome(&submit(&s, "second", Delivery::Queue, "m2").await),
        Admission::Pending
    );
    assert_eq!(
        outcome(&submit(&s, "third", Delivery::Queue, "m3").await),
        Admission::Pending
    );
    let ids: Vec<_> = s
        .app
        .queued_inputs(&s.id)
        .into_iter()
        .map(|i| (i.client_msg_id, i.seq))
        .collect();
    assert_eq!(ids, [("m2".to_string(), 2), ("m3".to_string(), 3)]);

    std::fs::write(&gate, "").unwrap();
    events.until_turns_ready(3).await;

    let requests = requests.lock().unwrap().clone();
    // The first turn made two requests (the tool call, then its answer), and
    // each queued message made one of its own.
    assert_eq!(requests.len(), 4);
    assert_eq!(user_texts(&requests[1].messages), ["first"]);
    assert_eq!(user_texts(&requests[2].messages), ["first", "second"]);
    assert_eq!(
        user_texts(&requests[3].messages),
        ["first", "second", "third"]
    );

    // Whatever followed the third `TurnReady` would be a fourth turn.
    let events = events.events();
    let delivered: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            ServerEvent::InputDelivered {
                client_msg_id,
                starts_turn,
                ..
            } => Some((client_msg_id.clone(), *starts_turn)),
            _ => None,
        })
        .collect();
    assert_eq!(
        delivered,
        [
            ("m1".to_string(), true),
            ("m2".to_string(), true),
            ("m3".to_string(), true)
        ]
    );
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, ServerEvent::TurnReady { .. }))
            .count(),
        3,
        "three turns ended"
    );
    // The status line counted what waited.
    let waiting: Vec<u32> = events
        .iter()
        .filter_map(|e| match e {
            ServerEvent::StatusChanged { status } => Some(status.queued_inputs),
            _ => None,
        })
        .collect();
    assert!(waiting.is_empty() || waiting.contains(&2), "{waiting:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_interrupt_stops_the_turn_and_leaves_every_tool_call_answered() {
    let dir = scratch();
    let (started, gate) = (dir.join("started"), dir.join("gate"));
    let command = gated(&started, &gate);
    let (provider, requests) = FnProvider::new(move |n, _| match n {
        0 => tool_calls(&[
            ("c1", "shell", json!({ "command": command })),
            ("c2", "shell", json!({ "command": "echo never" })),
        ]),
        _ => text("understood"),
    });
    let s = test_session(fake_config(), provider, "dangerous", "").await;
    let mut events = Listener::on(&s).await;

    submit(&s, "start the long job", Delivery::Steer, "m1").await;
    wait_for_file(&started).await;
    // An older queued message waits too: the interrupt goes ahead of it.
    submit(&s, "later", Delivery::Queue, "m2").await;
    let sent = submit(&s, "stop, do this instead", Delivery::Interrupt, "m3").await;
    assert_eq!(outcome(&sent), Admission::Pending);
    events.until_turns_ready(3).await;

    let requests = requests.lock().unwrap().clone();
    assert!(requests.len() >= 3, "the interrupt and the queue each ran");
    let after_interrupt = &requests[1].messages;
    assert_answered(after_interrupt);
    assert_eq!(
        user_texts(after_interrupt).last().map(String::as_str),
        Some("stop, do this instead")
    );
    // The batch that was cut short gave both calls a result.
    let transcript = s.handle.lock().await;
    for id in ["c1", "c2"] {
        let results = results_of(&transcript.messages, id);
        assert_eq!(results.len(), 1, "{id} has one result");
        assert!(results[0].1, "{id} ended as an error: {results:?}");
    }
    drop(transcript);
    // The queued message came after it.
    assert_eq!(
        user_texts(&requests.last().unwrap().messages)
            .last()
            .map(String::as_str),
        Some("later")
    );

    let events = events.events();
    assert!(
        events
            .iter()
            .any(|e| matches!(e, ServerEvent::TurnCancelled { .. })),
        "clients are told the turn stopped"
    );
    let delivered: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            ServerEvent::InputDelivered {
                client_msg_id,
                starts_turn,
                ..
            } => Some((client_msg_id.clone(), *starts_turn)),
            _ => None,
        })
        .collect();
    assert_eq!(
        delivered,
        [
            ("m1".to_string(), true),
            ("m3".to_string(), true),
            ("m2".to_string(), true)
        ],
        "the interrupt went ahead of the older queued message"
    );
}

fn results_of(messages: &[TranscriptMessage], id: &str) -> Vec<(String, bool)> {
    crate::testing::results_in(messages, id)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_same_client_msg_id_twice_is_admitted_once() {
    let (provider, requests) = FnProvider::new(|_, _| text("ok"));
    let s = test_session(fake_config(), provider, "dangerous", "").await;
    let mut events = Listener::on(&s).await;

    let first = submit(&s, "hello", Delivery::Steer, "same").await;
    assert_eq!(outcome(&first), Admission::Started);
    let again = submit(&s, "hello", Delivery::Steer, "same").await;
    assert_eq!(outcome(&again), Admission::Duplicate);
    let (ServerEvent::InputAdmitted { seq: a, .. }, ServerEvent::InputAdmitted { seq: b, .. }) =
        (&first, &again)
    else {
        unreachable!()
    };
    assert_eq!(a, b, "a repeat reports the first admission's number");
    events.until_turns_ready(1).await;
    // Still a repeat once the message was delivered and left the queue.
    let late = submit(&s, "hello", Delivery::Queue, "same").await;
    assert_eq!(outcome(&late), Admission::Duplicate);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(requests.lock().unwrap().len(), 1, "one turn ran");
    assert_eq!(
        s.handle
            .lock()
            .await
            .messages
            .iter()
            .filter(|m| m.role == Role::User)
            .count(),
        1
    );
    // A different id is a different message.
    assert_eq!(
        outcome(&submit(&s, "hello", Delivery::Steer, "other").await),
        Admission::Started
    );
    events.until_turns_ready(1).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_repeat_while_the_first_waits_does_not_queue_a_second_copy() {
    let dir = scratch();
    let (started, gate) = (dir.join("started"), dir.join("gate"));
    let command = gated(&started, &gate);
    let (provider, _requests) = FnProvider::new(move |n, _| match n {
        0 => tool_calls(&[("c1", "shell", json!({ "command": command }))]),
        _ => text("ok"),
    });
    let s = test_session(fake_config(), provider, "dangerous", "").await;
    let mut events = Listener::on(&s).await;
    submit(&s, "go", Delivery::Steer, "m1").await;
    wait_for_file(&started).await;
    submit(&s, "tabs", Delivery::Steer, "m2").await;
    let again = submit(&s, "tabs", Delivery::Steer, "m2").await;
    assert_eq!(outcome(&again), Admission::Duplicate);
    assert_eq!(s.app.queued_inputs(&s.id).len(), 1);
    std::fs::write(&gate, "").unwrap();
    events.until_turns_ready(1).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_steer_to_a_compacting_turn_waits_for_the_turn_to_end() {
    let dir = scratch();
    let (started, gate) = (dir.join("started"), dir.join("gate"));
    let command = gated(&started, &gate);
    let (provider, requests) = FnProvider::new(move |n, _| match n {
        0 => tool_calls(&[("c1", "shell", json!({ "command": command }))]),
        _ => text("ok"),
    });
    let s = test_session(fake_config(), provider, "dangerous", "").await;
    let mut events = Listener::on(&s).await;
    submit(&s, "go", Delivery::Steer, "m1").await;
    wait_for_file(&started).await;

    // What the runner notes while a compaction holds the slot.
    s.app.inputs.set_compacting(&s.id, true);
    let steer = submit(&s, "tabs", Delivery::Steer, "m2").await;
    s.app.inputs.set_compacting(&s.id, false);
    let ServerEvent::InputAdmitted {
        delivery,
        outcome,
        note,
        ..
    } = steer
    else {
        unreachable!()
    };
    assert_eq!(delivery, Delivery::Queue);
    assert_eq!(outcome, Admission::Pending);
    assert!(note.is_some_and(|n| n.contains("compacting")));
    assert_eq!(s.app.queued_inputs(&s.id)[0].delivery, Delivery::Queue);

    // Queued, so it did not join the running turn: its own turn follows.
    std::fs::write(&gate, "").unwrap();
    events.until_turns_ready(2).await;
    assert_eq!(requests.lock().unwrap().len(), 3);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn escape_interrupts_for_oldest_once_and_keeps_rest_in_fifo_order() {
    let dir = scratch();
    let (started, gate) = (dir.join("started"), dir.join("gate"));
    let command = gated(&started, &gate);
    let (provider, requests) = FnProvider::new(move |n, _| match n {
        0 => tool_calls(&[("c1", "shell", json!({ "command": command }))]),
        _ => text("ok"),
    });
    let s = test_session(fake_config(), provider, "dangerous", "").await;
    let mut events = Listener::on(&s).await;
    submit(&s, "first", Delivery::Steer, "m1").await;
    wait_for_file(&started).await;
    submit(&s, "second", Delivery::Queue, "m2").await;
    submit(&s, "third", Delivery::Queue, "m3").await;
    s.app.interrupt_for_queue(&s.id, None).await.unwrap();
    events.until_turns_ready(3).await;
    let requests = requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 3, "cancelled turn makes no second request");
    assert_eq!(user_texts(&requests[1].messages), ["first", "second"]);
    assert_eq!(
        user_texts(&requests[2].messages),
        ["first", "second", "third"]
    );
    let events = events.events();
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, ServerEvent::TurnCancelled { .. }))
            .count(),
        1
    );
    let delivered: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            ServerEvent::InputDelivered { client_msg_id, .. } => Some(client_msg_id.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(delivered, ["m1", "m2", "m3"]);
    assert!(s.app.queued_inputs(&s.id).is_empty());
    // The old gate is not needed: the cancellation stopped the tool.
    assert!(!gate.exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pulled_back_handoff_dedups_retries_but_not_a_new_turn() {
    let dir = scratch();
    let (started, gate) = (dir.join("started"), dir.join("gate"));
    let second_started = dir.join("second-started");
    let second_gate = dir.join("second-gate");
    let first_command = gated(&started, &gate);
    let second_command = gated(&second_started, &second_gate);
    let (provider, _) = FnProvider::new(move |n, _| match n {
        0 => tool_calls(&[("c1", "shell", json!({ "command": first_command }))]),
        1 => tool_calls(&[("c2", "shell", json!({ "command": second_command }))]),
        _ => text("ok"),
    });
    let s = test_session(fake_config(), provider, "dangerous", "").await;
    let mut events = Listener::on(&s).await;
    submit(&s, "first", Delivery::Steer, "m1").await;
    wait_for_file(&started).await;
    submit(&s, "waiting", Delivery::Queue, "q1").await;
    s.app
        .interrupt_for_queue(&s.id, Some("old-handoff"))
        .await
        .unwrap();
    s.app.remove_queued(&s.id, "q1").await.unwrap();
    s.app
        .interrupt_for_queue(&s.id, Some("old-handoff"))
        .await
        .unwrap();
    events.until_turns_ready(1).await;
    assert_eq!(
        events
            .events()
            .iter()
            .filter(|e| matches!(e, ServerEvent::TurnCancelled { .. }))
            .count(),
        1,
        "a retry of the old handoff is ignored"
    );

    // Legacy SendMessage runs a turn without InputDelivered. Reusing the old
    // transition id cannot cancel it, but a new Escape transition must.
    let app = s.app.clone();
    let id = s.id.clone();
    let cancel = CancellationToken::new();
    s.app
        .active_turns
        .lock()
        .await
        .insert(s.id.clone(), cancel.clone());
    let turn = tokio::spawn(async move {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        app.send_message(
            &id,
            vec![ContentBlock::Text {
                text: "legacy".into(),
            }],
            tx,
            cancel,
        )
        .await
        .unwrap();
    });
    wait_for_file(&second_started).await;
    s.app
        .interrupt_for_queue(&s.id, Some("old-handoff"))
        .await
        .unwrap();
    assert_eq!(
        events
            .events()
            .iter()
            .filter(|e| matches!(e, ServerEvent::TurnCancelled { .. }))
            .count(),
        0,
        "the daemon deduplicates the stale id even on a new turn"
    );
    s.app
        .interrupt_for_queue(&s.id, Some("new-handoff"))
        .await
        .unwrap();
    turn.await.unwrap();
    assert_eq!(
        events
            .events()
            .iter()
            .filter(|e| matches!(e, ServerEvent::TurnCancelled { .. }))
            .count(),
        1,
        "a fresh id cancels the new turn"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn escape_on_idle_empty_queue_is_a_noop() {
    let (provider, requests) = FnProvider::new(|_, _| text("ok"));
    let s = test_session(fake_config(), provider, "dangerous", "").await;
    let mut events = Listener::on(&s).await;
    s.app.interrupt_for_queue(&s.id, None).await.unwrap();
    assert!(requests.lock().unwrap().is_empty());
    submit(&s, "after", Delivery::Queue, "m1").await;
    events.until_turns_ready(1).await;
    assert_eq!(requests.lock().unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queued_messages_can_be_listed_edited_and_removed_while_they_wait() {
    let dir = scratch();
    let (started, gate) = (dir.join("started"), dir.join("gate"));
    let command = gated(&started, &gate);
    let (provider, requests) = FnProvider::new(move |n, _| match n {
        0 => tool_calls(&[("c1", "shell", json!({ "command": command }))]),
        _ => text("ok"),
    });
    let s = test_session(fake_config(), provider, "dangerous", "").await;
    let mut events = Listener::on(&s).await;
    submit(&s, "go", Delivery::Steer, "m1").await;
    wait_for_file(&started).await;
    submit(&s, "one", Delivery::Queue, "q1").await;
    submit(&s, "two", Delivery::Queue, "q2").await;
    submit(&s, "three", Delivery::Queue, "q3").await;

    let listed = s.app.list_queue(&s.id).await.unwrap();
    let ServerEvent::InputQueue { items, .. } = listed else {
        unreachable!()
    };
    let texts: Vec<_> = items.iter().map(|i| i.text.as_str()).collect();
    assert_eq!(texts, ["one", "two", "three"]);

    let edited = s
        .app
        .edit_queued(
            &s.id,
            "q2",
            "two, edited".to_string(),
            Vec::new(),
            Vec::new(),
        )
        .await
        .unwrap();
    let ServerEvent::InputQueue { items, .. } = edited else {
        unreachable!()
    };
    assert_eq!(items[1].text, "two, edited");
    assert_eq!(items[1].seq, 3, "it keeps its place");

    let removed = s.app.remove_queued(&s.id, "q1").await.unwrap();
    let ServerEvent::InputRemoved { item, .. } = removed else {
        unreachable!()
    };
    assert_eq!(item.text, "one");
    let repeated = s.app.remove_queued(&s.id, "q1").await.unwrap();
    let ServerEvent::InputRemoved { item: receipt, .. } = repeated else {
        unreachable!()
    };
    assert_eq!(
        receipt, item,
        "a lost reply can be recovered without reviving it"
    );
    assert!(
        s.app
            .queued_inputs(&s.id)
            .iter()
            .all(|queued| queued.client_msg_id != "q1"),
        "it is still gone"
    );
    assert!(
        s.app
            .edit_queued(&s.id, "nope", "x".to_string(), Vec::new(), Vec::new())
            .await
            .is_err()
    );
    // Every change went to the clients.
    let snapshots: Vec<Vec<QueuedInput>> = events
        .events()
        .into_iter()
        .filter_map(|e| match e {
            ServerEvent::InputQueue { items, .. } => Some(items),
            _ => None,
        })
        .collect();
    assert!(snapshots.len() >= 3);
    assert_eq!(snapshots.last().unwrap().len(), 2);

    std::fs::write(&gate, "").unwrap();
    events.until_turns_ready(3).await;
    let requests = requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 4);
    assert_eq!(
        user_texts(&requests[2].messages).last().map(String::as_str),
        Some("two, edited")
    );
    assert_eq!(
        user_texts(&requests[3].messages).last().map(String::as_str),
        Some("three")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hook_that_blocks_a_prompt_blocks_a_steer_too() {
    let hooks = RecordingHooks::answering(HookScript {
        prompt: Some(PromptSubmitResult::Block {
            reason: "no secrets".to_string(),
        }),
        ..HookScript::default()
    });
    let (provider, requests) = FnProvider::new(|_, _| text("ok"));
    let s = test_session_with_hooks(fake_config(), provider, "dangerous", "", Some(hooks)).await;
    let refused = s
        .app
        .submit_input(
            &s.id,
            "tui",
            submission("the key is hunter2", Delivery::Steer, "m1"),
        )
        .await
        .expect_err("blocked");
    assert!(refused.to_string().contains("no secrets"), "{refused}");
    assert!(s.app.queued_inputs(&s.id).is_empty());
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(requests.lock().unwrap().is_empty());
    // The refused id is free to use again.
    assert!(
        s.app
            .submit_input(&s.id, "tui", submission("  ", Delivery::Steer, "m2"))
            .await
            .is_err(),
        "empty text is refused"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn while_an_approval_waits_a_message_waits_and_an_interrupt_takes_its_place() {
    let (provider, requests) = FnProvider::new(|_, _| text("ok"));
    let s = test_session(fake_config(), provider, "dangerous", "").await;
    let mut events = Listener::on(&s).await;
    s.app.pending_approvals().lock().await.insert(
        "ap-1".to_string(),
        PendingApproval {
            session_id: s.id.clone(),
            standing: true,
            tool_use_id: "call-1".to_string(),
            tool_name: "shell".to_string(),
            args: json!({}),
            tool_asked: true,
            scope: Vec::new(),
            settled: Vec::new(),
            turn: None,
        },
    );
    // The open call must be answered before anything follows it.
    assert_eq!(
        outcome(&submit(&s, "tabs", Delivery::Steer, "m1").await),
        Admission::Pending
    );
    assert_eq!(
        outcome(&submit(&s, "later", Delivery::Queue, "m2").await),
        Admission::Pending
    );
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(requests.lock().unwrap().is_empty(), "no turn started");
    assert_eq!(s.app.queued_inputs(&s.id).len(), 2);

    // Interrupt supersedes the approval, as typed text does.
    assert_eq!(
        outcome(&submit(&s, "forget it", Delivery::Interrupt, "m3").await),
        Admission::Started
    );
    events.until_turns_ready(2).await;
    assert_eq!(s.pending_approval_count().await, 0);
    let requests = requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 2);
    // The interrupt came first, and the steer that waited for the paused turn
    // joined the one it started. The queued message got a turn of its own.
    assert_eq!(user_texts(&requests[0].messages), ["forget it", "tabs"]);
    assert_eq!(
        user_texts(&requests[1].messages),
        ["forget it", "tabs", "later"]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_comment_on_an_approval_joins_the_turn_as_a_steer() {
    let (provider, requests) = FnProvider::new(|n, _| match n {
        0 => tool_calls(&[("c1", "shell", json!({ "command": "echo ran" }))]),
        _ => text("ok"),
    });
    let s = test_session(fake_config(), provider, "regular", "").await;
    let events = s.send("go", CancellationToken::new()).await;
    let (items, _) = super::tool_exec::approval_request(&events).expect("approval");
    let mut decisions = super::tool_exec::approve_all(items);
    for decision in decisions.values_mut() {
        decision.reason = Some("but keep it quiet".to_string());
    }
    // The daemon holds the turn slot while the continuation runs.
    s.app
        .active_turns
        .lock()
        .await
        .insert(s.id.clone(), CancellationToken::new());
    let (result, _) = s.answer(decisions).await;
    s.app.active_turns.lock().await.remove(&s.id);
    result.expect("answered");

    let requests = requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 2);
    let second = &requests[1].messages;
    assert_eq!(
        user_texts(second).last().map(String::as_str),
        Some("but keep it quiet")
    );
    let last_result = second.iter().rposition(|m| m.role == Role::Tool).unwrap();
    let comment_at = second.iter().rposition(|m| m.role == Role::User).unwrap();
    assert!(comment_at > last_result, "after the tool result");
    // Comments on a denial go to the tool result, not to a steer.
    assert!(s.app.queued_inputs(&s.id).is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn text_the_owner_injects_as_the_users_joins_a_running_turn() {
    let dir = scratch();
    let (started, gate) = (dir.join("started"), dir.join("gate"));
    let command = gated(&started, &gate);
    let (provider, requests) = FnProvider::new(move |n, _| match n {
        0 => tool_calls(&[("c1", "shell", json!({ "command": command }))]),
        _ => text("ok"),
    });
    let s = test_session(fake_config(), provider, "dangerous", "").await;
    let mut events = Listener::on(&s).await;
    submit(&s, "go", Delivery::Steer, "m1").await;
    wait_for_file(&started).await;
    s.app
        .inject(
            &s.id,
            &crate::inject::InjectSender {
                client: "tui".to_string(),
                owner: true,
            },
            rb_schema::hook::NoteSpec::new("say", "also run the tests"),
            false,
            rb_schema::hook::Framing::User,
        )
        .await
        .expect("it joins the turn");
    std::fs::write(&gate, "").unwrap();
    events.until_turns_ready(1).await;
    let requests = requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        user_texts(&requests[1].messages),
        ["go", "also run the tests"]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_daemon_restart_keeps_the_queued_messages_and_a_client_starts_them() {
    let config = fake_config();
    let work = scratch();
    let first = Arc::new(build_engine(config.clone()).expect("engine"));
    let opened = first
        .open_session(
            None,
            "anthropic".to_string(),
            "claude-sonnet-4-5".to_string(),
            work.to_string_lossy().into_owned(),
        )
        .await
        .expect("open");
    let id = opened
        .iter()
        .find_map(|e| match e {
            ServerEvent::SessionOpened { session_id, .. } => Some(session_id.clone()),
            _ => None,
        })
        .expect("opened");
    // A turn is running, so these wait. (An approval stands in for it: it
    // also keeps them from starting.)
    first.pending_approvals().lock().await.insert(
        "ap-1".to_string(),
        PendingApproval {
            session_id: id.clone(),
            standing: true,
            tool_use_id: "call-1".to_string(),
            tool_name: "shell".to_string(),
            args: json!({}),
            tool_asked: true,
            scope: Vec::new(),
            settled: Vec::new(),
            turn: None,
        },
    );
    for (text, delivery, msg) in [
        ("one", Delivery::Queue, "q1"),
        ("two", Delivery::Queue, "q2"),
    ] {
        first
            .submit_input(&id, "tui", submission(text, delivery, msg))
            .await
            .expect("admitted");
    }
    assert_eq!(first.queued_inputs(&id).len(), 2);
    restart_daemon(first).await;

    let (provider, requests) = FnProvider::new(|_, _| text("ok"));
    // A second engine over the same data directory stands for a daemon that
    // stopped and came back.
    let second = Arc::new(build_engine(config.clone()).expect("engine"));
    second.set_provider_for_test(provider).await;
    let reopened = second
        .open_session(
            Some(id.clone()),
            "anthropic".to_string(),
            "claude-sonnet-4-5".to_string(),
            work.to_string_lossy().into_owned(),
        )
        .await
        .expect("resume");
    let queue = reopened
        .iter()
        .find_map(|e| match e {
            ServerEvent::InputQueue { items, .. } => Some(items.clone()),
            _ => None,
        })
        .expect("the resumed session lists its queue");
    let texts: Vec<_> = queue.iter().map(|i| (i.text.as_str(), i.seq)).collect();
    assert_eq!(texts, [("one", 1), ("two", 2)]);
    assert_eq!(
        second
            .status_snapshot(&id)
            .await
            .map(|status| status.queued_inputs),
        Some(2)
    );
    // Nothing started by itself.
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(requests.lock().unwrap().is_empty());
    // The admission counter and the repeat check survived too.
    let again = second
        .submit_input(&id, "tui", submission("one", Delivery::Queue, "q1"))
        .await
        .unwrap();
    assert_eq!(outcome(&again), Admission::Duplicate);

    assert!(second.run_queue(&id).await.unwrap());
    for _ in 0..1500 {
        if second.queued_inputs(&id).is_empty()
            && !second.active_turns.lock().await.contains_key(&id)
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let requests = requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 2, "one turn for each message");
    assert_eq!(user_texts(&requests[0].messages), ["one"]);
    assert_eq!(user_texts(&requests[1].messages), ["one", "two"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_transcript_shape_survives_a_steer() {
    let dir = scratch();
    let (started, gate) = (dir.join("started"), dir.join("gate"));
    let command = gated(&started, &gate);
    let (provider, _requests) = FnProvider::new(move |n, _| match n {
        0 => tool_calls(&[("c1", "shell", json!({ "command": command }))]),
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "dangerous", "").await;
    let mut events = Listener::on(&s).await;
    submit(&s, "go", Delivery::Steer, "m1").await;
    wait_for_file(&started).await;
    submit(&s, "tabs", Delivery::Steer, "m2").await;
    std::fs::write(&gate, "").unwrap();
    events.until_turns_ready(1).await;
    let transcript = s.handle.lock().await;
    let shape = roles(&transcript.messages);
    // user, assistant (call), tool (result), steer, notes if any, assistant.
    let mut core: Vec<Role> = shape.into_iter().filter(|r| *r != Role::Note).collect();
    core.retain(|r| *r != Role::System);
    assert_eq!(
        core,
        [
            Role::User,
            Role::Assistant,
            Role::Tool,
            Role::User,
            Role::Assistant
        ]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_holds_a_bounded_number_of_waiting_messages() {
    let (provider, _requests) = FnProvider::new(|_, _| text("ok"));
    let s = test_session(fake_config(), provider, "dangerous", "").await;
    // An approval holds every turn back, so what is sent waits.
    s.app.pending_approvals().lock().await.insert(
        "ap-1".to_string(),
        PendingApproval {
            session_id: s.id.clone(),
            standing: true,
            tool_use_id: "call-1".to_string(),
            tool_name: "shell".to_string(),
            args: json!({}),
            tool_asked: true,
            scope: Vec::new(),
            settled: Vec::new(),
            turn: None,
        },
    );
    for n in 0..crate::turns::MAX_WAITING {
        submit(&s, "wait", Delivery::Queue, &format!("m{n}")).await;
    }
    let refused = s
        .app
        .submit_input(
            &s.id,
            "tui",
            submission("one more", Delivery::Queue, "over"),
        )
        .await
        .expect_err("the queue is full");
    assert!(
        refused.to_string().contains("wait for this session"),
        "{refused}"
    );
    // The refused id was not spent, and taking one back makes room.
    s.app.remove_queued(&s.id, "m0").await.unwrap();
    assert_eq!(
        outcome(&submit(&s, "one more", Delivery::Queue, "over").await),
        Admission::Pending
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_steer_sent_while_a_call_waits_for_approval_joins_the_turn_after_the_answer() {
    let (provider, requests) = FnProvider::new(|n, _| match n {
        0 => tool_calls(&[("c1", "shell", json!({ "command": "echo ran" }))]),
        _ => text("ok"),
    });
    let s = test_session(fake_config(), provider, "regular", "").await;
    let events = s.send("go", CancellationToken::new()).await;
    let (items, _) = super::tool_exec::approval_request(&events).expect("approval");
    let decisions = super::tool_exec::approve_all(items);

    // The turn is paused: the steer waits, and no turn starts for it.
    assert_eq!(
        outcome(&submit(&s, "and keep it short", Delivery::Steer, "m1").await),
        Admission::Pending
    );
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(requests.lock().unwrap().len(), 1);
    assert_eq!(s.app.queued_inputs(&s.id).len(), 1);

    s.app
        .active_turns
        .lock()
        .await
        .insert(s.id.clone(), CancellationToken::new());
    let (result, _) = s.answer(decisions).await;
    s.app.active_turns.lock().await.remove(&s.id);
    result.expect("answered");

    let requests = requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 2, "the answer's request carries the steer");
    let second = &requests[1].messages;
    let result_at = second.iter().rposition(|m| m.role == Role::Tool).unwrap();
    let steer_at = second.iter().rposition(|m| m.role == Role::User).unwrap();
    assert!(steer_at > result_at);
    assert_eq!(
        user_texts(second).last().map(String::as_str),
        Some("and keep it short")
    );
    assert!(s.app.queued_inputs(&s.id).is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_steer_waiting_when_the_user_denies_the_call_starts_a_turn_of_its_own() {
    let (provider, requests) = FnProvider::new(|n, _| match n {
        0 => tool_calls(&[("c1", "shell", json!({ "command": "echo ran" }))]),
        _ => text("ok"),
    });
    let s = test_session(fake_config(), provider, "regular", "").await;
    let events = s.send("go", CancellationToken::new()).await;
    let (items, _) = super::tool_exec::approval_request(&events).expect("approval");
    let denials: HashMap<String, ApprovalDecision> = items
        .iter()
        .map(|item| (item.approval_id.clone(), ApprovalDecision::deny()))
        .collect();
    submit(&s, "do this instead", Delivery::Steer, "m1").await;

    s.app
        .active_turns
        .lock()
        .await
        .insert(s.id.clone(), CancellationToken::new());
    let (result, _) = s.answer(denials).await;
    s.app.active_turns.lock().await.remove(&s.id);
    result.expect("answered");
    // The denied turn is over. What waited starts the next one, as the
    // runner does once a turn frees its slot.
    let mut turns = Listener::on(&s).await;
    assert!(s.app.clone().run_queue(&s.id).await.unwrap());
    turns.until_turns_ready(1).await;

    let requests = requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 2);
    assert_answered(&requests[1].messages);
    assert_eq!(user_texts(&requests[1].messages), ["go", "do this instead"]);
}

/// The live policy key of a session names its mode, never its input: a
/// steer admitted into the queue moves only the authority revision the
/// review verdicts hold, so it defers the call a reviewer judged and
/// refuses no call nobody did. A real mode change moves the key.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_steer_moves_the_revision_but_not_the_policy_key() {
    let (provider, _) = FnProvider::new(|call, _| match call {
        0 => text("done"),
        _ => unreachable!(),
    });
    let s = test_session(fake_config(), provider, "dangerous", "").await;
    let context = s.app.resolve_turn_context(&s.id).await.unwrap();
    let setup = s
        .app
        .lead_turn_setup(&context, &s.id, CancellationToken::new());
    let key = setup.live_policy_key.as_ref().expect("a live key");
    let revision = setup.live_auth_revision.as_ref().expect("a revision");
    let (key_before, revision_before) = (key(), revision());
    context
        .steer
        .queue
        .admit(
            "m9",
            Delivery::Steer,
            vec![ContentBlock::Text {
                text: "and use tabs".into(),
            }],
            "tui".into(),
            Some("and use tabs".into()),
        )
        .expect("admitted");
    assert_eq!(key(), key_before, "a steer is not a policy change");
    assert_eq!(
        revision(),
        revision_before + 1,
        "the revision the review verdicts hold moves"
    );
    s.app
        .set_permission_mode(&s.id, "plan".into())
        .await
        .unwrap();
    assert_ne!(key(), key_before, "a mode change is a policy change");
}

/// The live policy key is read without waiting on the runtime registry: a
/// session starting or ending elsewhere holds the registry's write lock for
/// a moment, and a call prepared in that moment was refused as "mode changed"
/// when its mode had not. The key holds while a writer holds the registry,
/// and still says the policy is unavailable once the runtime is replaced.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_policy_key_holds_while_the_runtime_registry_is_being_written() {
    let (provider, _) = FnProvider::new(|_, _| text("done"));
    let s = test_session(fake_config(), provider, "dangerous", "").await;
    let context = s.app.resolve_turn_context(&s.id).await.unwrap();
    let setup = s
        .app
        .lead_turn_setup(&context, &s.id, CancellationToken::new());
    let key = setup.live_policy_key.as_ref().expect("a live key");
    let before = key();
    {
        let _writer = s.app.sessions.runtimes_write_for_test().await;
        assert_eq!(key(), before, "a held registry is not a policy change");
    }
    s.app.sessions.remove_runtime(&s.id).await;
    assert_eq!(
        key(),
        "policy-unavailable",
        "a removed runtime has no policy"
    );
}
