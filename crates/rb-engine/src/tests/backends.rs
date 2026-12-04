//! Who runs a session's turns: the backend registered for the kind of its
//! provider entry, or the loop of `rb-agent`.

use super::*;
use crate::testing::{FnProvider, fake_config, test_session_with_backend, text};
use async_trait::async_trait;
use rb_agent::backend::{BackendCaps, TurnBackend};
use rb_agent::session::SessionLog;
use rb_schema::event::TurnEvent;
use std::sync::Mutex as StdMutex;

/// A backend that owns its loop: it answers every turn itself and never
/// calls the provider.
#[derive(Default)]
struct FakeBackend {
    /// The session and the user's words of each turn it ran.
    turns: StdMutex<Vec<(String, String)>>,
}

#[async_trait]
impl TurnBackend for FakeBackend {
    fn caps(&self) -> BackendCaps {
        BackendCaps { compaction: false }
    }

    async fn run(
        &self,
        setup: &TurnSetup,
        session: &mut SessionRecord,
        store: &dyn SessionLog,
        events: EventSink,
        _input: TurnInput,
        _options: RunTurnOptions,
    ) -> Result<TurnOutcome> {
        let asked = session
            .messages
            .iter()
            .rev()
            .find(|m| m.role == Role::User)
            .map(|m| {
                m.content
                    .iter()
                    .filter_map(|b| match b {
                        ContentBlock::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<String>()
            })
            .unwrap_or_default();
        self.turns
            .lock()
            .unwrap()
            .push((setup.session_id.clone(), asked));
        let reply = TranscriptMessage::assistant_text("from the backend");
        session.messages.push(reply.clone());
        store.save(session).await?;
        events.send(TurnEvent::AssistantMessageFinished { message: reply });
        Ok(TurnOutcome::Completed {
            stop_reason: rb_providers::StopReason::EndTurn,
        })
    }
}

/// The session of `test_session` talks to the provider `anthropic`, an entry
/// of kind `anthropic`.
const KIND: &str = "anthropic";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_backend_registered_for_the_kind_runs_the_turn() {
    let (provider, requests) = FnProvider::new(|_, _| text("from the provider"));
    let backend = Arc::new(FakeBackend::default());
    let s =
        test_session_with_backend(fake_config(), provider, "regular", KIND, backend.clone()).await;

    let events = s.send("hello", CancellationToken::new()).await;

    assert_eq!(
        backend.turns.lock().unwrap().as_slice(),
        [(s.id.clone(), "hello".to_string())],
        "the backend ran the turn, with the session and what the user said"
    );
    assert!(
        requests.lock().unwrap().is_empty(),
        "the provider was not called"
    );
    let answered = events.iter().any(|e| match e {
        ServerEvent::AssistantMessageFinished { message } => message
            .content
            .iter()
            .any(|b| matches!(b, ContentBlock::Text { text } if text == "from the backend")),
        _ => false,
    });
    assert!(
        answered,
        "the backend's events reach the client: {events:?}"
    );
    let record = s.handle.lock().await;
    assert_eq!(
        record.messages.last().map(|m| m.role),
        Some(Role::Assistant),
        "what the backend saved is the session"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_kind_with_no_backend_runs_the_loop_of_rb_agent() {
    let (provider, requests) = FnProvider::new(|_, _| text("from the provider"));
    let backend = Arc::new(FakeBackend::default());
    // The session's provider is of another kind than the backend's.
    let s = test_session_with_backend(
        fake_config(),
        provider,
        "regular",
        "openai-codex",
        backend.clone(),
    )
    .await;

    let events = s.send("hello", CancellationToken::new()).await;

    assert!(backend.turns.lock().unwrap().is_empty());
    assert_eq!(
        requests.lock().unwrap().len(),
        1,
        "the loop called the provider"
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, ServerEvent::AssistantMessageFinished { .. }))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn compact_leaves_a_session_whose_backend_compacts_for_itself() {
    let (provider, requests) = FnProvider::new(|_, _| text("a summary"));
    let backend = Arc::new(FakeBackend::default());
    let s =
        test_session_with_backend(fake_config(), provider, "regular", KIND, backend.clone()).await;
    let before = {
        let mut record = s.handle.lock().await;
        for turn in 0..4 {
            record
                .messages
                .push(TranscriptMessage::user_text(format!("question {turn}")));
            record
                .messages
                .push(TranscriptMessage::assistant_text(format!("answer {turn}")));
        }
        record.messages.len()
    };

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    s.app
        .clone()
        .compact_session(&s.id, None, tx, CancellationToken::new())
        .await
        .expect("compact_session");

    assert!(
        requests.lock().unwrap().is_empty(),
        "the native summarizer did not run"
    );
    assert_eq!(s.handle.lock().await.messages.len(), before, "untouched");
    let mut said = false;
    while let Ok(event) = rx.try_recv() {
        said |= matches!(event, ServerEvent::MessageAdded { message }
            if message.content.iter().any(|b| matches!(b,
                ContentBlock::Text { text } if text.contains("manages its own context"))));
    }
    assert!(said, "the client is told why nothing happened");
}
