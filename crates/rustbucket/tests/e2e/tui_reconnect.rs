//! A client that holds a session while its daemon is killed and started
//! again.
//!
//! The client is `rb-client`, the library the TUI is built on. It is
//! supervised the way the TUI's is: it knows how to start the daemon, so the
//! reconnect brings it back itself.

use crate::harness::{CHILD_LIMIT, Env, Script};
use rb_client::client::{DaemonClient, Incoming};
use rb_client::link::DaemonLink;
use rb_client::reconnect::{Backoff, ReattachKind, ReconnectUpdate, ResumeTarget};
use rb_client::view::SessionView;
use rb_ipc::stream::{Event, SessionEvent, SessionState};
use rb_ipc::{ClientRequest, ServerEvent};
use rb_schema::transcript::{ContentBlock, Role, TranscriptMessage};
use std::collections::HashSet;
use std::time::Duration;

const WAIT: Duration = Duration::from_secs(30);

/// Read the stream events of `client` up to and including the idle state
/// that ends a turn, handing each to `view` as the TUI would.
async fn until_idle(client: &dyn DaemonLink, view: &mut SessionView) -> Vec<SessionEvent> {
    let mut seen = Vec::new();
    loop {
        let incoming = tokio::time::timeout(WAIT, client.next_message())
            .await
            .expect("the turn never ended")
            .expect("the link closed mid-turn");
        view.apply(incoming.clone()).expect("reduce");
        if let Incoming::Session(event) = incoming {
            let idle = matches!(
                event.event,
                Event::State {
                    state: SessionState::Idle
                }
            );
            seen.push(event);
            if idle {
                return seen;
            }
        }
    }
}

fn say(session_id: &str, text: &str) -> ClientRequest {
    ClientRequest::SendMessage {
        session_id: session_id.to_string(),
        content: text.to_string(),
        mentions: Vec::new(),
        images: Vec::new(),
    }
}

fn text_of(message: &TranscriptMessage) -> String {
    message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

/// The texts of the assistant messages a stream carries, in order.
fn replies(events: &[SessionEvent]) -> Vec<String> {
    events
        .iter()
        .filter_map(|e| match &e.event {
            Event::AssistantMessage { message } => Some(text_of(message)),
            _ => None,
        })
        .collect()
}

/// The user and assistant texts of a transcript, in order.
fn conversation(view: &SessionView) -> Vec<(Role, String)> {
    view.transcript
        .messages
        .iter()
        .filter(|m| matches!(m.role, Role::User | Role::Assistant))
        .map(|m| (m.role, text_of(m)))
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_reattaches_after_server_is_killed_and_restarted() {
    let env = Env::new(Script::new().text("first reply").text("second reply")).await;
    let daemon = env.serve().await;

    // Attached to a session, the way the TUI is, and one turn in.
    let mut client = DaemonClient::connect_quiet(&env.daemon_paths().socket_path)
        .await
        .expect("connect");
    let launcher = env.daemon_launcher();
    let paths = env.daemon_paths();
    client.set_launcher(Some(std::sync::Arc::new(move || {
        let (paths, launcher) = (paths.clone(), launcher.clone());
        Box::pin(async move { rb_client::daemon::ensure_daemon_running(&paths, &launcher).await })
    })));
    let mut view = SessionView::default();
    let opened = client
        .request(ClientRequest::OpenSession {
            resume: None,
            provider: "fake".into(),
            model: "fake-1".into(),
            cwd: env.work_dir.to_string_lossy().into_owned(),
            add_dirs: Vec::new(),
            plugin_dirs: Vec::new(),
            trust_workspace: false,
            grants: Vec::new(),
            session_id: None,
            selection_override: None,
            self_dev: false,
            // The TUI's launch flag: the session survives the restart in it.
            dangerous: true,
            unlock: false,
        })
        .await
        .expect("open the session");
    let id = opened
        .iter()
        .find_map(|e| match e {
            ServerEvent::SessionOpened { session_id, .. } => Some(session_id.clone()),
            _ => None,
        })
        .expect("SessionOpened");
    for event in opened {
        view.apply(Incoming::Server(event)).expect("reduce");
    }
    client.request(say(&id, "one")).await.expect("send");
    let before = until_idle(&client, &mut view).await;
    assert_eq!(replies(&before), ["first reply"]);
    assert!(view.status.context.used > 0, "the status followed the turn");
    let last_seen = client.last_seq(&id).expect("the client saw the stream");
    assert_eq!(Some(last_seen), before.last().map(|e| e.seq));

    // The daemon is killed. The client's connection goes with it.
    env.stop_with_clients(daemon).await;
    tokio::time::timeout(WAIT, async {
        while client.next_message().await.is_some() {}
    })
    .await
    .expect("the connection stayed open after the daemon died");

    // Nothing answers now. The reconnect starts the daemon again and gets the
    // session back from the record the first one saved.
    let mut handle = client.reconnect(
        ResumeTarget {
            session_id: id.clone(),
            provider: "fake".into(),
            model: "fake-1".into(),
            cwd: env.work_dir.to_string_lossy().into_owned(),
            plugin_dirs: Vec::new(),
            unlock: true,
            from_seq: Some(last_seen),
        },
        Backoff {
            after_restart: Duration::ZERO,
            base: Duration::from_millis(50),
            cap: Duration::from_millis(200),
            jitter: Duration::ZERO,
        },
        8,
        true,
        None,
    );
    let reattached = loop {
        let update = tokio::time::timeout(CHILD_LIMIT, handle.recv())
            .await
            .expect("the reconnect never finished")
            .expect("the reconnect ended without a session");
        if let ReconnectUpdate::Done(done) = update {
            break *done;
        }
    };
    assert_eq!(reattached.kind, ReattachKind::Reopened);
    assert!(
        matches!(
            &reattached.resync,
            ServerEvent::SessionOpened { permission_mode, .. } if permission_mode == "dangerous"
        ),
        "the reopen carried the launch flag: {:?}",
        reattached.resync
    );
    // The daemon the reconnect started is stopped when `env` drops.

    // The answer carries the whole transcript once, and the status.
    view.apply(Incoming::Server(reattached.resync.clone()))
        .expect("reduce");
    for event in reattached.rest.clone() {
        view.apply(Incoming::Server(event)).expect("reduce");
    }
    assert_eq!(
        conversation(&view),
        [
            (Role::User, "one".to_string()),
            (Role::Assistant, "first reply".to_string()),
        ],
        "the transcript after the resync holds the first turn once"
    );
    assert_eq!(view.status.model, "fake-1");
    assert!(
        view.status.context.used > 0,
        "the status after the restart is the session's, not a blank"
    );

    // The next turn arrives through the new link.
    let client = reattached.client;
    client.request(say(&id, "two")).await.expect("send");
    let after = until_idle(client.as_ref(), &mut view).await;
    assert_eq!(replies(&after), ["second reply"]);

    // Each event of the stream arrived once: none twice, and the numbers
    // keep rising across the restart, so a client that kept the last one it
    // saw can always tell where it was.
    let seqs: Vec<u64> = before.iter().chain(&after).map(|e| e.seq).collect();
    assert_eq!(
        seqs.iter().collect::<HashSet<_>>().len(),
        seqs.len(),
        "an event arrived twice: {seqs:?}"
    );
    assert!(
        seqs.windows(2).all(|pair| pair[0] < pair[1]),
        "the stream went backwards: {seqs:?}"
    );
    assert!(after[0].seq >> 32 > last_seen >> 32);

    // Nothing was lost either: every event of the second turn is there, in
    // order, from the user's message to the idle state.
    let kinds: Vec<&str> = after
        .iter()
        .map(|e| match &e.event {
            Event::UserMessage { .. } => "user",
            Event::AssistantMessage { .. } => "assistant",
            Event::Usage { .. } => "usage",
            Event::Status { .. } => "status",
            Event::State { .. } => "idle",
            _ => "other",
        })
        .collect();
    let at = |name: &str| kinds.iter().position(|k| *k == name).expect(name);
    assert!(at("user") < at("assistant"), "{kinds:?}");
    assert!(at("assistant") < at("usage"), "{kinds:?}");
    assert!(at("usage") < at("status"), "{kinds:?}");
    assert_eq!(kinds.last(), Some(&"idle"), "{kinds:?}");
    assert_eq!(kinds.iter().filter(|k| **k == "user").count(), 1);
    assert_eq!(kinds.iter().filter(|k| **k == "assistant").count(), 1);

    assert_eq!(
        conversation(&view),
        [
            (Role::User, "one".to_string()),
            (Role::Assistant, "first reply".to_string()),
            (Role::User, "two".to_string()),
            (Role::Assistant, "second reply".to_string()),
        ],
        "the view the client keeps shows each message once"
    );
    // The model saw the first turn when it answered the second.
    let requests = env.server.requests();
    assert_eq!(requests.len(), 2);
    let sent = requests[1].to_string();
    assert!(
        sent.contains("first reply") && sent.contains("two"),
        "{sent}"
    );
}

/// The unlock of a launch is not its mode: a session that left `dangerous`
/// comes back where it was after a restart, and can still go back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reconnect_unlocks_the_session_without_putting_it_back_in_dangerous() {
    let env = Env::new(Script::new().text("first reply")).await;
    let daemon = env.serve().await;
    let mut client = DaemonClient::connect_quiet(&env.daemon_paths().socket_path)
        .await
        .expect("connect");
    let launcher = env.daemon_launcher();
    let paths = env.daemon_paths();
    client.set_launcher(Some(std::sync::Arc::new(move || {
        let (paths, launcher) = (paths.clone(), launcher.clone());
        Box::pin(async move { rb_client::daemon::ensure_daemon_running(&paths, &launcher).await })
    })));
    let mut view = SessionView::default();
    let opened = client
        .request(ClientRequest::OpenSession {
            resume: None,
            provider: "fake".into(),
            model: "fake-1".into(),
            cwd: env.work_dir.to_string_lossy().into_owned(),
            add_dirs: Vec::new(),
            plugin_dirs: Vec::new(),
            trust_workspace: false,
            grants: Vec::new(),
            session_id: None,
            selection_override: None,
            self_dev: false,
            dangerous: true,
            unlock: false,
        })
        .await
        .expect("open the session");
    let id = opened
        .iter()
        .find_map(|e| match e {
            ServerEvent::SessionOpened { session_id, .. } => Some(session_id.clone()),
            _ => None,
        })
        .expect("SessionOpened");
    for event in opened {
        view.apply(Incoming::Server(event)).expect("reduce");
    }
    client.request(say(&id, "one")).await.expect("send");
    until_idle(&client, &mut view).await;
    // The user leaves the mode the launch started in.
    client
        .request(ClientRequest::SetPermissionMode {
            session_id: id.clone(),
            mode: "plan".into(),
        })
        .await
        .expect("switch to plan");
    let last_seen = client.last_seq(&id);

    env.stop_with_clients(daemon).await;
    tokio::time::timeout(WAIT, async {
        while client.next_message().await.is_some() {}
    })
    .await
    .expect("the connection stayed open after the daemon died");

    let mut handle = client.reconnect(
        ResumeTarget {
            session_id: id.clone(),
            provider: "fake".into(),
            model: "fake-1".into(),
            cwd: env.work_dir.to_string_lossy().into_owned(),
            plugin_dirs: Vec::new(),
            unlock: true,
            from_seq: last_seen,
        },
        Backoff {
            after_restart: Duration::ZERO,
            base: Duration::from_millis(50),
            cap: Duration::from_millis(200),
            jitter: Duration::ZERO,
        },
        8,
        true,
        None,
    );
    let reattached = loop {
        let update = tokio::time::timeout(CHILD_LIMIT, handle.recv())
            .await
            .expect("the reconnect never finished")
            .expect("the reconnect ended without a session");
        if let ReconnectUpdate::Done(done) = update {
            break *done;
        }
    };
    assert_eq!(reattached.kind, ReattachKind::Reopened);
    assert!(
        matches!(
            &reattached.resync,
            ServerEvent::SessionOpened { permission_mode, .. } if permission_mode == "plan"
        ),
        "the session comes back in the mode it was in: {:?}",
        reattached.resync
    );
    // The unlock held, so the user can go back.
    reattached
        .client
        .request(ClientRequest::SetPermissionMode {
            session_id: id,
            mode: "dangerous".into(),
        })
        .await
        .expect("the launch's unlock survived the restart");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn server_restart_hands_over_two_idle_sessions_and_waits_for_clients() {
    use crate::harness::Holder;
    use serde_json::json;
    let todos = json!([
        {"content": "check handoff", "status": "in_progress"},
        {"content": "verify the list", "status": "pending"}
    ]);
    let env = Env::new(
        Script::new()
            .tool("c1", "todo_write", json!({"todos": todos}))
            .text("noted"),
    )
    .await;
    let mut daemon = env.serve().await;
    let (mut holder, first) = Holder::open(&env, None).await;
    holder
        .send(json!({"SendMessage": {"session_id": first, "content": "start the list"}}))
        .await;
    holder.until("TurnReady").await;
    let (_second, second) = Holder::open(&env, None).await;
    let restart = env.rb(&["server", "restart"]);
    let reconnect = async {
        tokio::time::timeout(CHILD_LIMIT, daemon.wait())
            .await
            .expect("old daemon exit")
            .unwrap();
        let paths = env.daemon_paths();
        let launcher = env.daemon_launcher();
        let target = rb_client::reconnect::Target {
            socket_path: env.daemon_paths().socket_path,
            launcher: Some(std::sync::Arc::new(move || {
                let paths = paths.clone();
                let launcher = launcher.clone();
                Box::pin(async move {
                    rb_client::daemon::ensure_daemon_running(&paths, &launcher).await
                })
            })),
            expected_build: None,
            kind: rb_ipc::ClientKind::Tui,
        };
        let mut clients = Vec::new();
        for session_id in [first, second] {
            let resumed = rb_client::reconnect::dial(
                &target,
                &ResumeTarget {
                    session_id: session_id.clone(),
                    provider: "fake".into(),
                    model: "fake-1".into(),
                    cwd: env.work_dir.to_string_lossy().into_owned(),
                    plugin_dirs: Vec::new(),
                    unlock: false,
                    from_seq: None,
                },
            )
            .await
            .expect("client reconnected");
            assert!(
                matches!(resumed.resync, ServerEvent::Subscribed { session_id: ref id, .. } | ServerEvent::SessionOpened { session_id: ref id, .. } if id == &session_id),
                "wrong session after handoff"
            );
            if clients.is_empty() {
                tokio::time::timeout(WAIT, async {
                    while let Some(event) = resumed.client.next_event().await {
                        if let ServerEvent::Plugin {
                            plugin,
                            name,
                            payload,
                            ..
                        } = event
                            && plugin == "todo"
                            && name == "items"
                            && !payload.is_null()
                        {
                            assert_eq!(payload, todos);
                            return;
                        }
                    }
                    panic!("client disconnected before the list arrived");
                })
                .await
                .expect("active list replayed on reconnect");
            }
            clients.push(resumed);
        }
        clients
    };
    let (out, _clients) = tokio::join!(restart, reconnect);
    assert_eq!(out.code, Some(0), "{}", out.stderr);
    assert!(
        out.stdout.contains("2 sessions kept · 2/2"),
        "{} {}",
        out.stdout,
        out.stderr
    );
}
