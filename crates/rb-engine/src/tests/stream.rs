//! What the session's stream carries that the turn itself does not send:
//! the `init` a client gets when it opens a session, and the one `result`
//! of every turn.

use super::*;
use crate::testing::{FnProvider, TestSession, fake_config, test_session, text};
use rb_ipc::ServerMessage;
use rb_ipc::stream::{Event, FailureKind, ResultSubtype, SessionEvent, SessionState};
use rb_providers::error::{ProviderError, ProviderErrorKind};
use rb_providers::{ProviderEventStream, ProviderRequest};
use rb_schema::hook::{Note, NoteSpec};

/// The stream events a client attached to the session's bus gets.
struct Watcher {
    rx: tokio::sync::mpsc::UnboundedReceiver<Arc<ServerMessage>>,
}

impl Watcher {
    async fn attach(app: &Engine, id: &str) -> Self {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        app.attach_writer(id, tx).await.expect("attach");
        Self { rx }
    }

    /// Wait for stream events until `done` accepts the ones seen so far, and
    /// return them all.
    async fn until(
        &mut self,
        what: &str,
        done: impl Fn(&[SessionEvent]) -> bool,
    ) -> Vec<SessionEvent> {
        let mut seen = Vec::new();
        while !done(&seen) {
            let message = tokio::time::timeout(Duration::from_secs(5), self.rx.recv())
                .await
                .unwrap_or_else(|_| panic!("no {what}; saw {seen:#?}"))
                .expect("the bus stays open");
            if let ServerMessage::Event(event) = message.as_ref() {
                seen.push(event.clone());
            }
        }
        seen
    }

    fn events(&mut self) -> Vec<SessionEvent> {
        let mut events = Vec::new();
        while let Ok(message) = self.rx.try_recv() {
            if let ServerMessage::Event(event) = message.as_ref() {
                events.push(event.clone());
            }
        }
        events
    }
}

/// Run a user turn the way the daemon does: through the turn runner, which
/// ends it with the result and the idle state.
async fn run_turn(s: &TestSession, message: &str) {
    let runner = TurnRunner::new(s.app.clone());
    let cancel = runner.claim(&s.id).await.expect("the slot is free");
    let bus = s.app.get_bus(&s.id).await.expect("bus");
    runner
        .run(
            s.id.clone(),
            bus,
            cancel,
            TurnWork::Message(vec![ContentBlock::Text {
                text: message.to_string(),
            }]),
        )
        .await;
}

fn results(events: &[SessionEvent]) -> Vec<&rb_ipc::stream::TurnResult> {
    events
        .iter()
        .filter_map(|e| match &e.event {
            Event::Result(result) => Some(result),
            _ => None,
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_turn_ends_with_one_result_and_then_the_idle_state() {
    let (provider, _) = FnProvider::new(|_, _| text("all done"));
    let s = test_session(fake_config(), provider, "regular", "").await;
    let mut watcher = Watcher::attach(&s.app, &s.id).await;

    run_turn(&s, "go").await;

    let events = watcher.events();
    let results = results(&events);
    assert_eq!(results.len(), 1, "{events:?}");
    let result = results[0];
    assert_eq!(result.subtype, ResultSubtype::Success);
    assert!(!result.is_error);
    assert_eq!(result.result, "all done");
    assert_eq!(result.num_turns, 1);
    assert_eq!(result.resume.as_deref(), Some(s.id.as_str()));
    assert_eq!(result.provider.as_deref(), Some("anthropic"));
    let turn_id = events
        .iter()
        .find_map(|e| matches!(e.event, Event::Result(_)).then(|| e.turn_id.clone()))
        .flatten();
    assert!(turn_id.is_some(), "the result belongs to its turn");
    let last_two: Vec<&Event> = events.iter().rev().take(2).map(|e| &e.event).collect();
    assert!(
        matches!(
            last_two.as_slice(),
            [
                Event::State {
                    state: SessionState::Idle
                },
                Event::Result(_)
            ]
        ),
        "the result comes right before the idle state: {last_two:?}"
    );

    // The next turn has a result of its own.
    run_turn(&s, "again").await;
    assert_eq!(results_of(&mut watcher), 1);
}

fn results_of(watcher: &mut Watcher) -> usize {
    results(&watcher.events()).len()
}

struct RejectingProvider(ProviderErrorKind);

#[async_trait::async_trait]
impl Provider for RejectingProvider {
    async fn send(&self, _request: ProviderRequest) -> anyhow::Result<ProviderEventStream> {
        Err(ProviderError::new(self.0, "HTTP 401: invalid x-api-key").into())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rejected_key_fails_the_turn_as_an_auth_error() {
    let s = test_session(
        fake_config(),
        Arc::new(RejectingProvider(ProviderErrorKind::Auth)),
        "regular",
        "",
    )
    .await;
    let mut watcher = Watcher::attach(&s.app, &s.id).await;

    run_turn(&s, "go").await;

    let events = watcher.events();
    let error = events
        .iter()
        .find_map(|e| match &e.event {
            Event::Error {
                code,
                message,
                retryable,
            } => Some((code.clone(), message.clone(), *retryable)),
            _ => None,
        })
        .expect("an error event");
    assert_eq!(error.0, "auth_error");
    assert!(error.1.contains("401"), "{error:?}");
    assert!(!error.2, "sending the same key again cannot work");
    let results = results(&events);
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].subtype, ResultSubtype::Error);
    assert_eq!(results[0].failure_kind, Some(FailureKind::AuthError));
    assert_eq!(results[0].error.as_deref(), Some(error.1.as_str()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_overloaded_provider_is_a_retryable_provider_error() {
    let s = test_session(
        fake_config(),
        Arc::new(RejectingProvider(ProviderErrorKind::Overloaded)),
        "regular",
        "",
    )
    .await;
    let mut watcher = Watcher::attach(&s.app, &s.id).await;

    run_turn(&s, "go").await;

    let events = watcher.events();
    let retryable = events.iter().find_map(|e| match &e.event {
        Event::Error {
            code, retryable, ..
        } if code == "provider_error" => Some(*retryable),
        _ => None,
    });
    assert_eq!(retryable, Some(true));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_init_says_what_the_session_runs_on() {
    let (provider, _) = FnProvider::new(|_, _| text("unused"));
    let s = test_session(fake_config(), provider, "plan", "").await;
    let mut watcher = Watcher::attach(&s.app, &s.id).await;

    s.app.announce_init(&s.id, "0.1.0+test").await;

    let events = watcher.events();
    assert_eq!(events.len(), 1);
    let Event::Init(init) = &events[0].event else {
        panic!("not an init: {events:?}");
    };
    assert_eq!(events[0].session_id, s.id);
    assert_eq!(init.provider, "anthropic");
    assert_eq!(init.version, "0.1.0+test");
    assert_eq!(init.permission_mode, "plan");
    assert_eq!(init.cwd, s.work.to_string_lossy());
    assert!(!init.resumed);
    assert!(
        init.plugins.is_empty(),
        "no plugin is named, and the runtime is no plugin: {:?}",
        init.plugins
    );
    for tool in ["read_file", "shell", "spawn"] {
        assert!(
            init.tools.contains(&tool.to_string()),
            "{tool}: {:?}",
            init.tools
        );
    }
    let mut sorted = init.tools.clone();
    sorted.sort();
    assert_eq!(init.tools, sorted, "the tools are listed in order");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_session_takes_the_id_a_client_chose_once() {
    let (dir, config) = held_config();
    let app = Arc::new(build_engine(config).expect("build_engine"));
    let cwd = dir.path().to_string_lossy().to_string();
    let id = uuid::Uuid::new_v4().to_string();
    let open = |resume: Option<String>, id: Option<String>| {
        app.open_session_with(
            resume,
            "anthropic".to_string(),
            "claude-sonnet-4-5".to_string(),
            cwd.clone(),
            crate::OpenOptions {
                session_id: id,
                ..crate::OpenOptions::default()
            },
        )
    };

    let events = open(None, Some(id.clone())).await.expect("a new id");
    let opened = events.iter().find_map(|e| match e {
        ServerEvent::SessionOpened { session_id, .. } => Some(session_id.clone()),
        _ => None,
    });
    assert_eq!(opened.as_deref(), Some(id.as_str()));

    // The id is taken while the session is open, and after it is saved.
    let taken = open(None, Some(id.clone())).await.expect_err("taken");
    assert!(taken.to_string().contains("already exists"), "{taken}");
    assert_eq!(
        crate::Refusal::code_of(&taken),
        Some(rb_ipc::ErrorCode::SessionExists)
    );

    // Only a UUID, in any case, and not for a session that resumes.
    for bad in ["../../etc/passwd", "short", ""] {
        let err = open(None, Some(bad.to_string())).await.expect_err(bad);
        assert!(err.to_string().contains("not a UUID"), "{bad}: {err}");
    }
    let err = open(Some(id.clone()), Some(uuid::Uuid::new_v4().to_string()))
        .await
        .expect_err("a resume has an id already");
    assert!(err.to_string().contains("cannot come with"), "{err}");
    let upper = open(None, Some(uuid::Uuid::new_v4().to_string().to_uppercase()))
        .await
        .expect("the form is normalized");
    let opened = upper.iter().find_map(|e| match e {
        ServerEvent::SessionOpened { session_id, .. } => Some(session_id.clone()),
        _ => None,
    });
    assert_eq!(opened.as_deref().map(str::to_lowercase), opened);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unknown_permission_mode_is_a_coded_refusal() {
    let (provider, _requests) = FnProvider::new(|_, _| text("unused"));
    let s = test_session(fake_config(), provider, "regular", "").await;
    let refused = s
        .app
        .set_permission_mode(&s.id, "nope".to_string())
        .await
        .expect_err("unknown mode");
    assert!(
        refused
            .to_string()
            .contains("unknown permission mode: nope"),
        "{refused}"
    );
    assert_eq!(
        crate::Refusal::code_of(&refused),
        Some(rb_ipc::ErrorCode::UnknownPermissionMode)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_runs_as_the_agent_a_client_names() {
    let (provider, requests) = FnProvider::new(|_, _| text("mapped"));
    let s = test_session(fake_config(), provider, "regular", "").await;
    register_test_agent(&s.app, &s.id, "mapper").await;
    // Explicit mode selection is durable, so this test's synthetic session
    // needs a log just as an opened session does.
    s.app
        .store
        .save(&*s.app.get_session(&s.id).await.unwrap().lock().await)
        .await
        .unwrap();

    // An agent nobody defined is refused, and nothing changes.
    let unknown = s
        .app
        .set_run_options(&s.id, None, None, None, Some("wizard".into()), None, false)
        .await
        .expect_err("unknown agent");
    assert!(
        unknown.to_string().contains("unknown agent wizard"),
        "{unknown}"
    );
    assert!(unknown.to_string().contains("mapper"), "{unknown}");
    assert_eq!(
        crate::Refusal::code_of(&unknown),
        Some(rb_ipc::ErrorCode::UnknownAgent)
    );
    let unknown_mode = s
        .app
        .set_run_options(&s.id, None, None, None, None, Some("nope".into()), false)
        .await
        .expect_err("unknown mode");
    assert!(
        unknown_mode
            .to_string()
            .contains("unknown permission mode: nope"),
        "{unknown_mode}"
    );
    assert_eq!(
        crate::Refusal::code_of(&unknown_mode),
        Some(rb_ipc::ErrorCode::UnknownPermissionMode)
    );
    let runtime = s.app.get_runtime(&s.id).await.unwrap();
    assert!(runtime.lead_agent().is_none());

    let events = s
        .app
        .set_run_options(
            &s.id,
            None,
            None,
            None,
            Some("mapper".into()),
            Some("plan".into()),
            false,
        )
        .await
        .expect("a known agent");
    assert!(matches!(
        events.last(),
        Some(ServerEvent::RunOptionsSet { .. })
    ));
    assert_eq!(runtime.current_mode().await, "plan", "the flag wins");
    assert_eq!(runtime.lead_agent().map(|a| a.name), Some("mapper".into()));

    s.send("map it", CancellationToken::new()).await;

    let request = requests.lock().unwrap()[0].clone();
    let system: String = request.system.iter().map(|b| b.text.as_str()).collect();
    assert!(
        system.contains("you are mapper"),
        "the agent's prompt leads: {system}"
    );
}

fn has_result(events: &[SessionEvent]) -> bool {
    events.iter().any(|e| matches!(e.event, Event::Result(_)))
}

fn has_idle(events: &[SessionEvent]) -> bool {
    events.iter().any(|e| {
        matches!(
            e.event,
            Event::State {
                state: SessionState::Idle
            }
        )
    })
}

/// A wake turn that claims the session the moment it is free must not put
/// its first events into the turn that just ended, and its events must not
/// come before that turn's result. The result goes out while the turn still
/// holds the slot: the test holds the slot table, which keeps the runner
/// from freeing the slot, and the result has to be on the stream anyway.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_turn_ends_with_its_result_before_it_frees_the_session() {
    let (provider, _) = FnProvider::new(|_, _| text("all done"));
    let s = test_session(fake_config(), provider, "regular", "").await;
    let mut watcher = Watcher::attach(&s.app, &s.id).await;
    let runner = TurnRunner::new(s.app.clone());
    let cancel = runner.claim(&s.id).await.expect("the slot is free");
    let bus = s.app.get_bus(&s.id).await.expect("bus");

    let held = s.app.active_turns.lock().await;
    let turn = tokio::spawn({
        let id = s.id.clone();
        async move {
            runner
                .run(
                    id,
                    bus,
                    cancel,
                    TurnWork::Message(vec![ContentBlock::Text {
                        text: "go".to_string(),
                    }]),
                )
                .await;
        }
    });

    let events = watcher
        .until("a result while the slot is held", has_result)
        .await;
    assert!(!has_idle(&events), "the idle state says the slot is free");
    assert!(held.contains_key(&s.id), "the turn still holds the slot");
    drop(held);
    turn.await.expect("the turn ends");
    let rest = watcher.until("the idle state", has_idle).await;
    assert!(!has_result(&rest), "one result: {rest:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_wake_turn_that_fails_does_not_end_as_a_success() {
    let s = test_session(
        fake_config(),
        Arc::new(RejectingProvider(ProviderErrorKind::Auth)),
        "regular",
        "",
    )
    .await;
    let mut watcher = Watcher::attach(&s.app, &s.id).await;
    s.app.inject_queue(&s.id).push(
        Note::from_source("client:test", NoteSpec::new("ping", "a job ended")),
        true,
    );

    s.app.clone().spawn_wake_drain(s.id.clone());
    let events = watcher.until("the wake's idle state", has_idle).await;

    let results = results(&events);
    assert_eq!(results.len(), 1, "{events:?}");
    assert_eq!(results[0].subtype, ResultSubtype::Error, "{:?}", results[0]);
    assert!(results[0].is_error);
    assert_eq!(results[0].failure_kind, Some(FailureKind::AuthError));
    assert!(
        results[0]
            .error
            .as_deref()
            .is_some_and(|e| e.contains("401")),
        "{:?}",
        results[0]
    );
    // Nobody asked for the turn, so its failure is not an event of its own.
    assert!(
        !events
            .iter()
            .any(|e| matches!(e.event, Event::Error { .. })),
        "{events:?}"
    );
}
