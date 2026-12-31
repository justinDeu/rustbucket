//! Tests that drive the real connection loop (`handle_connection`) over a
//! socket pair, the way a client does. The loop reads one request at a time,
//! so a request that awaits long work inline leaves every later request,
//! `CancelTurn` above all, unread until that work ends.

use super::*;
use rb_engine_testing::{
    FnProvider, TestSession, fake_config, register_test_agent, test_session, text, tool_calls,
    wait_for_file,
};
use rb_ipc::ApprovalDecision;
use rb_providers::{Provider, ProviderEvent, ProviderEventStream, ProviderRequest, StopReason};
use serde_json::json;
use std::time::{Duration, Instant};
use tokio::io::Lines;
use tokio::net::unix::OwnedReadHalf;

/// How long a reply that needs no long work may take.
const PROMPT: Duration = Duration::from_secs(2);

/// How long a test waits for what a reload or a registration ends in: the
/// engine builds its scripts again, which takes a second in a debug build
/// and more on a busy machine. Only a hang reaches it.
const RELOAD: Duration = Duration::from_secs(30);

/// How long a teardown that ends a session may take: the close stops the
/// session's turn and runs its end hooks, which on a loaded machine takes
/// seconds. A hang still fails, a slow but working close does not.
pub(super) const TEARDOWN: Duration = Duration::from_secs(30);

#[tokio::test]
async fn bad_openings_do_not_hold_up_a_healthy_client() {
    let (provider, _) = FnProvider::new(|_, _| text("unused"));
    let s = test_session(fake_config(), provider, "dangerous", "").await;
    for opening in [b"not json\n".as_slice(), &[b'x'; 65]] {
        let mut bad = Client::connect_with_limits(
            &s.app,
            rb_ipc::ClientKind::Client,
            ConnLimits {
                frame: 64,
                ..ConnLimits::default()
            },
        );
        bad.writer.write_all(opening).await.unwrap();
        tokio::time::timeout(PROMPT, bad.server)
            .await
            .unwrap()
            .unwrap();
    }
    let mut healthy = Client::connect(&s.app);
    healthy.send(ClientRequest::GetVersion).await;
    assert!(healthy.next_within(PROMPT).await.is_some());
    healthy.writer.shutdown().await.unwrap();
    tokio::time::timeout(PROMPT, healthy.server)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn shutdown_cancels_a_silent_opening() {
    let (provider, _) = FnProvider::new(|_, _| text("unused"));
    let s = test_session(fake_config(), provider, "dangerous", "").await;
    let (_silent, server) = UnixStream::pair().unwrap();
    let (tx, rx) = watch::channel(true);
    tokio::time::timeout(
        PROMPT,
        handle_connection(
            server,
            s.app.clone(),
            Arc::new(tx),
            rx,
            Arc::new(AtomicUsize::new(1)),
            Arc::from("test"),
            ConnLimits::default(),
        ),
    )
    .await
    .unwrap()
    .unwrap();
}

#[tokio::test]
async fn bounded_frames_reject_without_waiting_for_newline() {
    let (mut peer, server) = tokio::io::duplex(64);
    peer.write_all(b"123456789").await.unwrap();
    let mut frames = Frames::new(server, 8);
    assert_eq!(
        frames.next_line().await.unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn development_ipc_survives_disconnect_dedups_and_cancels() {
    use rb_ipc::development::*;
    let (provider, _) = FnProvider::new(|_, _| text("unused"));
    let s = test_session(fake_config(), provider, "dangerous", "").await;
    std::fs::write(s.work.join("input"), "source").unwrap();
    let request: DevelopmentSubmit = serde_json::from_value(json!({
        "operation_id":"ipc-one", "workflow":"fixture", "source":{
            "worktree":s.work.to_string_lossy(), "branch":"fixture", "revision":"fixture-full-revision",
            "inputs":{"input":"41cf6794ba4200b839c53531555f0f3998df4cbb01a4d5cb0b94e3ca5e23947d"}
        }, "stages":[{"name":"build","program":"/bin/sh","args":["-c","sleep 0.1; printf candidate > output; printf x >> count"],"timeout_secs":2,"artifacts":["output"]}]
    })).unwrap();
    let mut client = Client::connect(&s.app);
    client.attach(&s.id).await;
    // A second client holds the session while the first one reconnects. A
    // headless one: the input of the first, when it leaves, goes to an
    // interactive client, and this one is to take it back.
    let mut keeper = Client::connect_as(&s.app, rb_ipc::ClientKind::Headless);
    keeper.attach(&s.id).await;
    client
        .send(ClientRequest::DevelopmentSubmit {
            session_id: s.id.clone(),
            request: Box::new(request.clone()),
        })
        .await;
    client
        .until("development admission", PROMPT, |e| match e {
            ServerEvent::DevelopmentStatus { status } => Some(status.clone()),
            ServerEvent::Error { message, .. } => panic!("{message}"),
            _ => None,
        })
        .await;
    client.writer.shutdown().await.unwrap();
    drop(client.lines);
    client.server.await.unwrap();
    let mut client = Client::connect(&s.app);
    client.attach(&s.id).await;
    client
        .send(ClientRequest::DevelopmentSubmit {
            session_id: s.id.clone(),
            request: Box::new(request.clone()),
        })
        .await;
    let (mut status, _) = client
        .until("development reconnect", PROMPT, |e| match e {
            ServerEvent::DevelopmentStatus { status } => Some(status.clone()),
            ServerEvent::Error { message, .. } => panic!("{message}"),
            _ => None,
        })
        .await;
    let deadline = Instant::now() + Duration::from_secs(5);
    while matches!(
        status.state,
        DevelopmentState::Queued | DevelopmentState::Running
    ) {
        assert!(
            Instant::now() < deadline,
            "development did not finish: {status:?}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
        client
            .send(ClientRequest::DevelopmentStatus {
                session_id: s.id.clone(),
                operation_id: "ipc-one".into(),
            })
            .await;
        status = client
            .until("development completion", PROMPT, |e| match e {
                ServerEvent::DevelopmentStatus { status } => Some(status.clone()),
                ServerEvent::Error { message, .. } => panic!("{message}"),
                _ => None,
            })
            .await
            .0;
    }
    assert_eq!(status.state, DevelopmentState::Succeeded);
    assert_eq!(
        std::fs::read(
            std::path::Path::new(&status.artifacts[0].path)
                .parent()
                .unwrap()
                .join("source/count")
        )
        .unwrap(),
        b"x"
    );
    assert!(!s.work.join("count").exists());
    let mut slow = request;
    slow.operation_id = "ipc-cancel".into();
    slow.stages[0].args[1] = "sleep 10".into();
    client
        .send(ClientRequest::DevelopmentSubmit {
            session_id: s.id.clone(),
            request: Box::new(slow),
        })
        .await;
    client
        .until("second admission", PROMPT, |e| {
            matches!(e, ServerEvent::DevelopmentStatus { .. }).then_some(())
        })
        .await;
    client
        .send(ClientRequest::DevelopmentCancel {
            session_id: s.id.clone(),
            operation_id: "ipc-cancel".into(),
        })
        .await;
    client
        .until("cancel", PROMPT, |e| match e {
            ServerEvent::DevelopmentStatus { status } => {
                assert_eq!(status.state, DevelopmentState::Cancelled);
                Some(())
            }
            _ => None,
        })
        .await;
    client
        .send(ClientRequest::DevelopmentStatus {
            session_id: s.id.clone(),
            operation_id: "ipc-one".into(),
        })
        .await;
    client
        .until("status", PROMPT, |e| {
            matches!(e, ServerEvent::DevelopmentStatus { .. }).then_some(())
        })
        .await;
    s.app.shutdown_jobs().await;
    client.writer.shutdown().await.unwrap();
    drop(client.lines);
    client.server.await.unwrap();
}

/// Each development request reaches its own operation through the session's
/// gate: a client that does not own the session is refused before the gate,
/// and plan mode refuses each at its served tool. A refusal reads as the
/// gate's reason.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_development_request_reaches_its_own_gated_operation() {
    use rb_ipc::development::*;
    let (provider, _) = FnProvider::new(|_, _| text("unused"));
    let s = test_session(fake_config(), provider, "plan", "").await;
    std::fs::write(s.work.join("input"), "source").unwrap();
    let request: DevelopmentSubmit = serde_json::from_value(json!({
        "operation_id":"gated", "workflow":"fixture", "source":{
            "worktree":s.work.to_string_lossy(), "branch":"fixture", "revision":"fixture-full-revision",
            "inputs":{"input":"41cf6794ba4200b839c53531555f0f3998df4cbb01a4d5cb0b94e3ca5e23947d"}
        }, "stages":[{"name":"build","program":"/bin/sh","args":["-c","printf x > ran"],"timeout_secs":2}]
    })).unwrap();
    let requests = || {
        [
            ClientRequest::DevelopmentSubmit {
                session_id: s.id.clone(),
                request: Box::new(request.clone()),
            },
            ClientRequest::DevelopmentStatus {
                session_id: s.id.clone(),
                operation_id: "gated".into(),
            },
            ClientRequest::DevelopmentCancel {
                session_id: s.id.clone(),
                operation_id: "gated".into(),
            },
        ]
    };
    let mut client = Client::connect(&s.app);
    let error = |e: &ServerEvent| match e {
        ServerEvent::Error { message, .. } => Some(message.clone()),
        ServerEvent::DevelopmentStatus { status } => panic!("admitted: {status:?}"),
        _ => None,
    };
    for request in requests() {
        client.send(request).await;
        let (message, _) = client.until("owner refusal", PROMPT, error).await;
        assert!(!message.contains("development call"), "{message}");
    }
    client.attach(&s.id).await;
    let mut refusals = Vec::new();
    for request in requests() {
        client.send(request).await;
        refusals.push(client.until("gate refusal", PROMPT, error).await.0);
    }
    // A name the session does not serve would read "serves no": each
    // request reached its own tool, and the mode refused it there.
    for message in &refusals {
        assert_eq!(
            message, "development call refused: permission denied by mode policy",
            "{refusals:?}"
        );
    }
    assert!(!s.work.join("ran").exists());
    s.app.shutdown_jobs().await;
    client.writer.shutdown().await.unwrap();
    drop(client.lines);
    client.server.await.unwrap();
}

/// One client connection to a `handle_connection` task. It speaks protocol
/// 2 and reads what the daemon sends as the protocol 1 events each message
/// stands for, so a test reads replies, pushes and the session's stream in
/// the order they came.
struct Client {
    lines: Lines<BufReader<OwnedReadHalf>>,
    writer: tokio::net::unix::OwnedWriteHalf,
    /// The server side of the connection: finishes once the loop has ended
    /// and every task holding the connection's channel is done.
    server: tokio::task::JoinHandle<()>,
    said_hello: bool,
    /// What the hello says this client is.
    kind: rb_ipc::ClientKind,
    /// The instance id the hello carries, if any.
    instance: Option<String>,
    next_id: u64,
    /// Events of a message read but not yet returned.
    pending: std::collections::VecDeque<ServerEvent>,
    /// Makes the stream's short lines whole, as a client's reader does.
    resolver: rb_ipc::stream::Resolver,
    /// Every line read, as it came.
    raw: Vec<String>,
}

impl Client {
    fn connect(app: &SharedApp) -> Self {
        Self::connect_as(app, rb_ipc::ClientKind::Client)
    }

    /// A client that says it is of `kind`.
    fn connect_as(app: &SharedApp, kind: rb_ipc::ClientKind) -> Self {
        Self::connect_with_limits(app, kind, ConnLimits::default())
    }

    /// A client whose connection is held to `limits`: the tests shrink the
    /// bounds so a violation needs no real megabytes or minutes.
    fn connect_with_limits(app: &SharedApp, kind: rb_ipc::ClientKind, limits: ConnLimits) -> Self {
        let (client, server) = UnixStream::pair().expect("socket pair");
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let app = app.clone();
        let server = tokio::spawn(async move {
            let _ = handle_connection(
                server,
                app,
                Arc::new(shutdown_tx),
                shutdown_rx,
                Arc::new(AtomicUsize::new(1)),
                Arc::from("0.1.0+test"),
                limits,
            )
            .await;
        });
        let (read, writer) = client.into_split();
        Self {
            lines: BufReader::new(read).lines(),
            writer,
            server,
            said_hello: false,
            kind,
            instance: None,
            next_id: 0,
            pending: Default::default(),
            resolver: Default::default(),
            raw: Vec::new(),
        }
    }

    async fn write(&mut self, message: &ClientMessage) {
        let line = encode_line(message).expect("serialize message");
        self.writer
            .write_all(line.as_bytes())
            .await
            .expect("write message");
    }

    /// Send `request`, after the hello the connection opens with.
    async fn send(&mut self, request: ClientRequest) {
        if !self.said_hello {
            self.said_hello = true;
            self.write(&ClientMessage::Hello(rb_ipc::Hello {
                protocol: rb_ipc::PROTOCOL_VERSION,
                client: "test".into(),
                client_kind: self.kind,
                instance: self.instance.clone(),
            }))
            .await;
        }
        self.next_id += 1;
        let id = self.next_id;
        self.write(&ClientMessage::Request { id, request }).await;
    }

    /// The next event, or `None` if nothing arrives within `wait`.
    async fn next_within(&mut self, wait: Duration) -> Option<ServerEvent> {
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            if let Some(event) = self.pending.pop_front() {
                return Some(event);
            }
            let line = tokio::time::timeout_at(deadline, self.lines.next_line())
                .await
                .ok()?
                .expect("read message")?;
            let message: ServerMessage = serde_json::from_str(&line).expect("parse message");
            if let Some(message) = self.resolver.read(message) {
                self.pending.extend(message.to_server_events());
            }
            self.raw.push(line);
        }
    }

    /// The stream events among the lines read so far.
    fn stream(&self) -> Vec<rb_ipc::stream::SessionEvent> {
        let mut resolver = rb_ipc::stream::Resolver::default();
        self.raw
            .iter()
            .filter_map(
                |line| match resolver.read(serde_json::from_str(line).ok()?) {
                    Some(ServerMessage::Event(event)) => Some(event),
                    _ => None,
                },
            )
            .collect()
    }

    /// Read events until one satisfies `pick`, returning it with everything
    /// read before it. Panics if `wait` passes first.
    async fn until<T>(
        &mut self,
        what: &str,
        wait: Duration,
        pick: impl Fn(&ServerEvent) -> Option<T>,
    ) -> (T, Vec<ServerEvent>) {
        let deadline = Instant::now() + wait;
        let mut skipped = Vec::new();
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let event = self
                .next_within(left)
                .await
                .unwrap_or_else(|| panic!("no {what} within {wait:?}; saw {skipped:?}"));
            if let Some(found) = pick(&event) {
                return (found, skipped);
            }
            skipped.push(event);
        }
    }

    async fn attach(&mut self, session_id: &str) {
        self.send(ClientRequest::AttachSession {
            session_id: session_id.to_string(),
        })
        .await;
        self.until("AttachAccepted", PROMPT, |e| {
            matches!(e, ServerEvent::AttachAccepted { .. }).then_some(())
        })
        .await;
    }

    /// A request answered without touching any session lock: if this comes
    /// back, the loop is reading.
    async fn assert_loop_reads(&mut self) -> Vec<ServerEvent> {
        self.send(ClientRequest::GetVersion).await;
        let (_, before) = self
            .until("VersionInfo", PROMPT, |e| {
                matches!(e, ServerEvent::VersionInfo { .. }).then_some(())
            })
            .await;
        before
    }
}

/// A reload over a claim nobody holds applies, and reports the problem with
/// its file and line: clients, those attached and those that connect after,
/// get the set of the new VM, which has the same plugins.
#[tokio::test]
async fn an_unheld_claim_reload_applies_and_clients_get_the_new_set() {
    let mut config = fake_config();
    config.settings.models_fetch_enabled = false;
    let dir = config.paths.config_dir.clone();
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("init.lua"), "").unwrap();
    let app = Arc::new(rb_engine_testing::build_engine(config).unwrap());
    let mut existing = Client::connect(&app);
    existing
        .send(ClientRequest::ListPlugins { session_id: None })
        .await;
    let (accepted, _) = existing
        .until("accepted plugin list", PROMPT, |e| match e {
            ServerEvent::PluginList { plugins, .. } => Some(plugins.clone()),
            _ => None,
        })
        .await;

    std::fs::write(
        dir.join("init.lua"),
        "rb.opt.claims={['tool_replace:web_fetch']='missing'}",
    )
    .unwrap();
    existing.send(ClientRequest::ReloadDaemonScripts).await;
    existing
        .until("reload with a problem", PROMPT, |e| match e {
            ServerEvent::DaemonScriptsReloaded { problems, .. }
                if problems
                    .iter()
                    .any(|p| p.contains("init.lua:") && p.contains("does not hold that claim")) =>
            {
                Some(())
            }
            _ => None,
        })
        .await;
    existing
        .send(ClientRequest::ListPlugins { session_id: None })
        .await;
    let (after, _) = existing
        .until("the same list", PROMPT, |e| match e {
            ServerEvent::PluginList { plugins, .. } => Some(plugins.clone()),
            _ => None,
        })
        .await;
    assert_eq!(after, accepted);

    let mut newcomer = Client::connect(&app);
    newcomer
        .write(&ClientMessage::Hello(rb_ipc::Hello {
            protocol: rb_ipc::PROTOCOL_VERSION,
            client: "after-a-reload-with-a-problem".into(),
            client_kind: rb_ipc::ClientKind::Client,
            instance: None,
        }))
        .await;
    newcomer
        .send(ClientRequest::ListPlugins { session_id: None })
        .await;
    let (listed, _) = newcomer
        .until("the newcomer's list", PROMPT, |e| match e {
            ServerEvent::PluginList { plugins, .. } => Some(plugins.clone()),
            _ => None,
        })
        .await;
    assert_eq!(listed, accepted);
    assert!(newcomer.raw.iter().any(|line| matches!(
        serde_json::from_str::<ServerMessage>(line),
        Ok(ServerMessage::Welcome(_))
    )));
    drop(newcomer.writer);
    newcomer.server.await.unwrap();
    drop(existing.writer);
    existing.server.await.unwrap();
}

/// A read-only observer must get the correlated terminal event, not a generic
/// error that leaves its usage refresh pending indefinitely.
#[tokio::test]
async fn read_only_usage_query_finishes_with_matching_failure() {
    let (provider, _) = FnProvider::new(|_, _| text("unused"));
    let s = test_session(fake_config(), provider, "regular", "").await;
    let mut owner = Client::connect(&s.app);
    let mut observer = Client::connect(&s.app);
    owner.attach(&s.id).await;
    observer.attach(&s.id).await;
    observer
        .send(ClientRequest::ListProviderUsage {
            session_id: s.id.clone(),
            request_id: "observer-refresh".into(),
        })
        .await;
    observer
        .until("matching usage failure", PROMPT, |e| match e {
            ServerEvent::ProviderUsageFailed {
                session_id,
                request_id,
            } => (session_id == &s.id && request_id == "observer-refresh").then_some(()),
            _ => None,
        })
        .await;
}

/// Registration and script reload affect the daemon's provider registry,
/// not just the connection making the request. Both buses must notify their
/// observers before the mutation's reply is delivered.
#[tokio::test]
async fn registry_mutations_invalidate_other_attached_clients() {
    let (provider, _) = FnProvider::new(|_, _| text("unused"));
    let s = test_session(fake_config(), provider, "regular", "").await;
    let mut requester = Client::connect(&s.app);
    let mut observer = Client::connect(&s.app);
    requester.attach(&s.id).await;
    observer.attach(&s.id).await;
    let other_session = rb_agent::session::SessionRecord::new(
        "anthropic",
        "claude-sonnet-4-5",
        &s.work.to_string_lossy(),
    );
    let other_id = other_session.id.clone();
    s.app.insert_session_for_test(other_session).await;
    s.app
        .insert_bus_for_test(
            &other_id,
            Arc::new(rb_engine::bus::SessionBus::new(&other_id)),
        )
        .await;
    let mut other_observer = Client::connect(&s.app);
    other_observer.attach(&other_id).await;

    for request in [
        ClientRequest::RegisterProvider {
            session_id: s.id.clone(),
            provider: "zai-coding".into(),
            auth: rb_ipc::RegisterAuthChoice::Stored {
                key: "test-key".into(),
            },
        },
        ClientRequest::ReloadDaemonScripts,
    ] {
        let before = s.app.provider_usage_epoch();
        requester.send(request).await;
        let (epoch, _) = observer
            .until("observer invalidation", RELOAD, |e| match e {
                ServerEvent::ProviderUsageInvalidated { epoch } if *epoch > before => Some(*epoch),
                _ => None,
            })
            .await;
        assert_eq!(epoch, s.app.provider_usage_epoch());
        let (requester_epoch, _) = requester
            .until("requester invalidation", RELOAD, |e| match e {
                ServerEvent::ProviderUsageInvalidated { epoch } if *epoch > before => Some(*epoch),
                _ => None,
            })
            .await;
        assert_eq!(requester_epoch, epoch);
        let (other_epoch, _) = other_observer
            .until("other session invalidation", RELOAD, |e| match e {
                ServerEvent::ProviderUsageInvalidated { epoch } if *epoch > before => Some(*epoch),
                _ => None,
            })
            .await;
        assert_eq!(other_epoch, epoch);
    }
}

/// The handshake tells a client what a new session needs before it opens:
/// the default provider and model, and whether the provider that signs in
/// through a browser has no stored sign-in (this data dir has none).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_handshake_reports_the_defaults_and_a_missing_sign_in() {
    let (provider, _) = FnProvider::new(|_, _| text("unused"));
    let s = test_session(fake_config(), provider, "regular", "").await;
    let mut client = Client::connect(&s.app);

    client.send(ClientRequest::GetVersion).await;
    let (reply, _) = client
        .until("VersionInfo", PROMPT, |e| match e {
            ServerEvent::VersionInfo {
                protocol,
                default_provider,
                default_model,
                login_required,
                ..
            } => Some((
                *protocol,
                default_provider.clone(),
                default_model.clone(),
                *login_required,
            )),
            _ => None,
        })
        .await;

    assert_eq!(
        reply,
        (
            Some(rb_ipc::PROTOCOL_VERSION),
            Some(s.app.default_selection().await.0),
            Some(s.app.default_selection().await.1),
            Some(true),
        )
    );
}

/// Regression: `rustbucket run` printed "unknown provider ." when the provider the
/// config asked for was not registered, because the daemon reported an empty
/// default and nothing else. The handshake carries the name it asked for.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_handshake_names_the_provider_boot_asked_for_when_it_is_not_registered() {
    let (provider, _) = FnProvider::new(|_, _| text("unused"));
    // The config asks for anthropic. Only zai-coding is registered.
    let config = rb_engine_testing::fake_config_registering(&["zai-coding"]);
    let asked = config.settings.provider.as_str().to_string();
    let s = test_session(config, provider, "regular", "").await;
    let mut client = Client::connect(&s.app);

    client
        .write(&ClientMessage::Hello(rb_ipc::Hello {
            protocol: rb_ipc::PROTOCOL_VERSION,
            client: "test".to_string(),
            client_kind: Default::default(),
            instance: None,
        }))
        .await;
    let line = tokio::time::timeout(PROMPT, client.lines.next_line())
        .await
        .expect("a welcome arrives")
        .expect("read")
        .expect("a line");
    let Ok(rb_ipc::ServerMessage::Welcome(welcome)) = decode_line(&line) else {
        panic!("expected a welcome: {line}");
    };

    assert_eq!(welcome.default_provider.as_deref(), Some(""));
    assert_eq!(welcome.requested_provider.as_deref(), Some(asked.as_str()));
}

/// Regression: every client start connected once only to see whether the
/// daemon answers, and the daemon logged a warning and wrote a refusal for it.
/// A connection that closes without sending a line is not refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_connection_that_closes_without_a_word_is_not_refused() {
    let (provider, _) = FnProvider::new(|_, _| text("unused"));
    let s = test_session(fake_config(), provider, "regular", "").await;
    let mut client = Client::connect(&s.app);

    client
        .writer
        .shutdown()
        .await
        .expect("close the write half");

    let line = tokio::time::timeout(PROMPT, client.lines.next_line())
        .await
        .expect("the daemon ends the connection")
        .expect("read");
    assert_eq!(line, None, "nothing is written to a probe");
    tokio::time::timeout(PROMPT, client.server)
        .await
        .expect("the connection task ends")
        .expect("no panic");
}

/// A client that does speak, but not this protocol, is still told why.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_connection_that_opens_with_something_else_is_refused_with_a_reason() {
    let (provider, _) = FnProvider::new(|_, _| text("unused"));
    let s = test_session(fake_config(), provider, "regular", "").await;
    let mut client = Client::connect(&s.app);

    client
        .writer
        .write_all(b"{\"nonsense\":true}\n")
        .await
        .expect("write");

    let line = tokio::time::timeout(PROMPT, client.lines.next_line())
        .await
        .expect("a refusal arrives")
        .expect("read")
        .expect("a line");
    assert!(line.contains("opens with hello"), "{line}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_child_approval_is_answered_while_its_parent_holds_the_turn_slot() {
    let (provider, _) = FnProvider::new(|call, _| match call {
        0 => tool_calls(&[(
            "spawn-worker",
            "spawn",
            json!({"agent":"executor", "background": false, "task":"write a file", "mode":"regular"}),
        )]),
        1 => tool_calls(&[(
            "child-write",
            "write_file",
            json!({"path":"approved-child", "content":"done"}),
        )]),
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "dangerous", "").await;
    let mut client = Client::connect(&s.app);
    client.attach(&s.id).await;
    client
        .send(ClientRequest::SendMessage {
            session_id: s.id.clone(),
            content: "go".into(),
            mentions: Vec::new(),
            images: Vec::new(),
        })
        .await;
    let (item, _) = client
        .until(
            "child approval",
            Duration::from_secs(10),
            |event| match event {
                ServerEvent::BatchApprovalRequested {
                    session_id, items, ..
                } if session_id == &s.id => items.first().cloned(),
                _ => None,
            },
        )
        .await;
    assert!(item.served);
    assert!(item.reason.contains("Agent executor"));
    assert!(s.app.turn_running(&s.id));
    assert!(!s.work.join("approved-child").exists());
    client.assert_loop_reads().await;
    client
        .send(ClientRequest::BatchApprovalResponse {
            session_id: s.id.clone(),
            decisions: HashMap::from([(
                item.approval_id.clone(),
                ApprovalDecision::approve_once(),
            )]),
        })
        .await;
    let (_, events) = client
        .until("parent resumes", Duration::from_secs(10), |event| {
            matches!(event, ServerEvent::TurnReady { .. }).then_some(())
        })
        .await;
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, ServerEvent::Error { .. })),
        "{events:?}"
    );
    assert!(events.iter().any(|event| matches!(event,
        ServerEvent::BatchApprovalResolved { approval_ids, .. } if approval_ids.contains(&item.approval_id)
    )));
    assert_eq!(
        std::fs::read_to_string(s.work.join("approved-child")).unwrap(),
        "done"
    );
    assert!(!s.result_of("spawn-worker").await.1);
    assert!(s.app.served_approvals_event(&s.id).await.is_none());
}

#[tokio::test]
async fn legacy_owner_send_records_original_admission_text() {
    let (provider, _) = FnProvider::new(|_, _| text("done"));
    let s = test_session(fake_config(), provider, "regular", "").await;
    let mut client = Client::connect(&s.app);
    client.attach(&s.id).await;
    client
        .send(ClientRequest::SendMessage {
            session_id: s.id.clone(),
            content: "my exact request".into(),
            mentions: Vec::new(),
            images: Vec::new(),
        })
        .await;
    client
        .until("turn ready", Duration::from_secs(10), |event| {
            matches!(event, ServerEvent::TurnReady { .. }).then_some(())
        })
        .await;
    let record = s.app.store().load(&s.id).await.unwrap();
    assert_eq!(
        record
            .owner_intent()
            .map(|input| input.text.as_str())
            .collect::<Vec<_>>(),
        ["my exact request"]
    );
}

/// Regression: approving a tool call ran the approved tools, and the rest of
/// the turn, inline in the connection loop. A `CancelTurn` sent while an
/// approved `sleep 60` ran was not read until the sleep finished.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_stops_a_tool_that_ran_after_an_approval() {
    let (provider, _) = FnProvider::new(|call, _| match call {
        0 => tool_calls(&[(
            "call-sleep",
            "shell",
            json!({ "command": "echo started; touch ready; sleep 60", "timeout_secs": 120 }),
        )]),
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "regular", "").await;
    let mut client = Client::connect(&s.app);
    client.attach(&s.id).await;

    client
        .send(ClientRequest::SendMessage {
            session_id: s.id.clone(),
            content: "go".to_string(),
            mentions: Vec::new(),
            images: Vec::new(),
        })
        .await;
    let (items, _) = client
        .until(
            "BatchApprovalRequested",
            Duration::from_secs(10),
            |e| match e {
                ServerEvent::BatchApprovalRequested { items, .. } => Some(items.clone()),
                _ => None,
            },
        )
        .await;
    client
        .send(ClientRequest::BatchApprovalResponse {
            session_id: s.id.clone(),
            decisions: items
                .iter()
                .map(|item| (item.approval_id.clone(), ApprovalDecision::approve_once()))
                .collect(),
        })
        .await;
    wait_for_file(&s.work.join("ready")).await;

    client
        .send(ClientRequest::CancelTurn {
            session_id: s.id.clone(),
        })
        .await;
    client
        .until("TurnReady after cancel", rb_testing::HANG_LIMIT, |e| {
            matches!(e, ServerEvent::TurnReady { .. }).then_some(())
        })
        .await;

    let (_, is_error) = s.result_of("call-sleep").await;
    assert!(
        is_error,
        "the cancelled call is answered with an error result"
    );
    assert!(s.app.running_turns() == 0, "the turn slot is free again");
}

/// A second approval for a session whose continuation is still running gets
/// the single-turn error, as a second SendMessage does, and leaves the
/// running turn's token alone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn second_approval_during_a_continuation_is_rejected() {
    let (provider, _) = FnProvider::new(|call, _| match call {
        0 => tool_calls(&[(
            "call-sleep",
            "shell",
            json!({ "command": "touch ready; sleep 60", "timeout_secs": 120 }),
        )]),
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "regular", "").await;
    let mut client = Client::connect(&s.app);
    client.attach(&s.id).await;
    client
        .send(ClientRequest::SendMessage {
            session_id: s.id.clone(),
            content: "go".to_string(),
            mentions: Vec::new(),
            images: Vec::new(),
        })
        .await;
    let (items, _) = client
        .until(
            "BatchApprovalRequested",
            Duration::from_secs(10),
            |e| match e {
                ServerEvent::BatchApprovalRequested { items, .. } => Some(items.clone()),
                _ => None,
            },
        )
        .await;
    let approve = |s: &TestSession| ClientRequest::BatchApprovalResponse {
        session_id: s.id.clone(),
        decisions: items
            .iter()
            .map(|item| (item.approval_id.clone(), ApprovalDecision::approve_once()))
            .collect(),
    };
    client.send(approve(&s)).await;
    wait_for_file(&s.work.join("ready")).await;
    let running = s.app.turn_token_for_test(&s.id);

    client.send(approve(&s)).await;
    client
        .until("single-turn error", PROMPT, |e| match e {
            ServerEvent::Error { message, .. } => {
                message.contains("already in progress").then_some(())
            }
            _ => None,
        })
        .await;
    let still = s.app.turn_token_for_test(&s.id);

    client
        .send(ClientRequest::CancelTurn {
            session_id: s.id.clone(),
        })
        .await;
    client
        .until("TurnReady", Duration::from_secs(3), |e| {
            matches!(e, ServerEvent::TurnReady { .. }).then_some(())
        })
        .await;

    // The running turn keeps its cancel token: cancelling the token the map
    // held after the rejected approval reaches the running turn's handle.
    let running = running.expect("a running turn has a cancel token");
    let still = still.expect("the running turn's cancel token stays registered");
    still.cancel();
    assert!(
        running.is_cancelled(),
        "the running turn keeps its cancel token"
    );
}

/// Regression: attaching to a session mid-turn awaited the session lock
/// (held for the whole turn) inline, so the attaching connection read nothing
/// until the turn ended.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn attach_to_a_session_mid_turn_leaves_the_loop_reading() {
    let (provider, _) = FnProvider::new(|_, _| text("done"));
    let s = test_session(fake_config(), provider, "regular", "").await;
    let mut client = Client::connect(&s.app);

    // The agent loop holds this lock for a turn.
    let turn = s.handle.lock().await;
    client
        .send(ClientRequest::AttachSession {
            session_id: s.id.clone(),
        })
        .await;
    let before = client.assert_loop_reads().await;
    assert!(
        !before
            .iter()
            .any(|e| matches!(e, ServerEvent::AttachAccepted { .. })),
        "the attach waits for the turn: {before:?}"
    );

    drop(turn);
    client
        .until("AttachAccepted", PROMPT, |e| {
            matches!(e, ServerEvent::AttachAccepted { .. }).then_some(())
        })
        .await;
}

/// Two attaches for one session on one connection: the second is rejected
/// even though both ran off the loop, and the first keeps input ownership.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_attaches_on_one_connection_attach_once() {
    let (provider, _) = FnProvider::new(|_, _| text("done"));
    let s = test_session(fake_config(), provider, "regular", "").await;
    let mut client = Client::connect(&s.app);

    let turn = s.handle.lock().await;
    for _ in 0..2 {
        client
            .send(ClientRequest::AttachSession {
                session_id: s.id.clone(),
            })
            .await;
    }
    client.assert_loop_reads().await;
    drop(turn);

    let mut accepted = Vec::new();
    let mut rejected = 0;
    while accepted.len() + rejected < 2 {
        let event = client
            .next_within(PROMPT)
            .await
            .expect("an answer for each attach");
        match event {
            ServerEvent::AttachAccepted { is_input_owner, .. } => accepted.push(is_input_owner),
            ServerEvent::AttachRejected { .. } => rejected += 1,
            _ => {}
        }
    }
    assert_eq!((accepted.as_slice(), rejected), (&[true][..], 1));
    let bus = s.app.get_bus(&s.id).await.expect("bus");
    assert_eq!(bus.writer_count(), 1, "the rejected attach left no writer");
}

/// After a handoff every client reconnects in the same millisecond. The
/// session keeps its input for the instance that owned it before, whichever
/// connection attaches first.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reserved_instance_owns_input_whatever_the_attach_order() {
    for reserved_first in [false, true] {
        let (provider, _) = FnProvider::new(|_, _| text("done"));
        let s = test_session(fake_config(), provider, "regular", "").await;
        let bus = s.app.get_bus(&s.id).await.expect("bus");
        bus.reserve_owner(
            "previous-owner".into(),
            std::time::Instant::now() + Duration::from_secs(60),
        );
        let mut observer = Client::connect(&s.app);
        observer.instance = Some("rustbucket-attach".into());
        let mut owner = Client::connect(&s.app);
        owner.instance = Some("previous-owner".into());
        let mut accepted = Vec::new();
        let order = if reserved_first {
            [&mut owner, &mut observer]
        } else {
            [&mut observer, &mut owner]
        };
        for client in order {
            client
                .send(ClientRequest::AttachSession {
                    session_id: s.id.clone(),
                })
                .await;
            let (is_input_owner, _) = client
                .until("AttachAccepted", PROMPT, |e| match e {
                    ServerEvent::AttachAccepted { is_input_owner, .. } => Some(*is_input_owner),
                    _ => None,
                })
                .await;
            accepted.push(is_input_owner);
        }
        let expected = if reserved_first {
            [true, false]
        } else {
            [false, true]
        };
        assert_eq!(
            accepted, expected,
            "reserved attaches first: {reserved_first}"
        );
        assert_eq!(bus.owner_instance().as_deref(), Some("previous-owner"));
    }
}

/// A child id is not authority to cancel it: only the parent's input owner
/// can reach the engine's cancellation path.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_agent_requires_parent_input_owner() {
    let (provider, _) = FnProvider::new(|_, _| text("done"));
    let s = test_session(fake_config(), provider, "regular", "").await;
    let mut owner = Client::connect(&s.app);
    owner.attach(&s.id).await;
    let mut observer = Client::connect(&s.app);
    observer.attach(&s.id).await;
    let mut unattached = Client::connect(&s.app);

    for client in [&mut observer, &mut unattached] {
        client
            .send(ClientRequest::CancelAgent {
                session_id: s.id.clone(),
                child_session_id: "known-child".into(),
            })
            .await;
        let ((message, code), _) = client
            .until("ownership refusal", PROMPT, |event| match event {
                ServerEvent::Error { message, code } => Some((message.clone(), *code)),
                _ => None,
            })
            .await;
        assert!(message.contains("owned by another client"), "{message}");
        assert_eq!(code, Some(rb_ipc::ErrorCode::NotOwner));
    }

    owner
        .send(ClientRequest::CancelAgent {
            session_id: s.id.clone(),
            child_session_id: "known-child".into(),
        })
        .await;
    let (message, _) = owner
        .until("engine cancellation reply", PROMPT, |event| match event {
            ServerEvent::Error { message, .. } => Some(message.clone()),
            _ => None,
        })
        .await;
    assert!(
        message.contains("no running child known-child"),
        "{message}"
    );
}

/// A monitor is its session owner's to cancel. While a swap drains, the
/// cancels of what it waits for, and of the swap, get through: the drain
/// never wedges the daemon.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancels_need_the_owner_and_pass_a_draining_daemon() {
    let (provider, _) = FnProvider::new(|_, _| text("done"));
    let s = test_session(fake_config(), provider, "regular", "").await;
    let mut owner = Client::connect(&s.app);
    owner.attach(&s.id).await;
    let mut observer = Client::connect(&s.app);
    observer.attach(&s.id).await;
    async fn error(client: &mut Client, what: &'static str) -> (String, Option<rb_ipc::ErrorCode>) {
        client
            .until(what, PROMPT, |event| match event {
                ServerEvent::Error { message, code } => Some((message.clone(), *code)),
                _ => None,
            })
            .await
            .0
    }
    observer
        .send(ClientRequest::CancelMonitor {
            session_id: s.id.clone(),
            monitor_id: "ghost".into(),
        })
        .await;
    let (message, code) = error(&mut observer, "ownership refusal").await;
    assert!(message.contains("owned by another client"), "{message}");
    assert_eq!(code, Some(rb_ipc::ErrorCode::NotOwner));

    // A swap drains: what it waits for, and the swap, can still be stopped.
    let epoch = s.app.begin_swap().unwrap();
    for (request, answer) in [
        (
            ClientRequest::CancelMonitor {
                session_id: s.id.clone(),
                monitor_id: "ghost".into(),
            },
            "unknown monitor id",
        ),
        (
            ClientRequest::CancelAgent {
                session_id: s.id.clone(),
                child_session_id: "ghost".into(),
            },
            "no running child",
        ),
        (
            ClientRequest::CancelSwap { generation: None },
            "runs no swaps",
        ),
    ] {
        owner.send(request).await;
        let (message, code) = error(&mut owner, "the engine's answer").await;
        assert!(message.contains(answer), "{message}");
        assert_ne!(code, Some(rb_ipc::ErrorCode::HandoffInProgress));
    }
    s.app.reopen_handoff(epoch).unwrap();
}

/// Other requests that wait on the session lock stay off the loop too. Both
/// run in the session's lane, so they answer in the order they were sent.
/// Both requests are ones that need the session record and answer at once
/// once the lock drops: a `ReloadPermissions` here rebuilds the daemon VM,
/// whose cost is whatever the machine gives it, so the answers would race a
/// wall-clock bound instead of the lock.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_lock_requests_mid_turn_leave_the_loop_reading() {
    let (provider, _) = FnProvider::new(|_, _| text("done"));
    let s = test_session(fake_config(), provider, "regular", "").await;
    let mut client = Client::connect(&s.app);
    client.attach(&s.id).await;

    let turn = s.handle.lock().await;
    client
        .send(ClientRequest::ListCommands {
            session_id: s.id.clone(),
        })
        .await;
    client
        .send(ClientRequest::ListDirs {
            session_id: s.id.clone(),
        })
        .await;
    let before = client.assert_loop_reads().await;
    assert!(
        !before.iter().any(|e| matches!(
            e,
            ServerEvent::CommandList { .. } | ServerEvent::WorkspaceRoots { .. }
        )),
        "both wait for the turn: {before:?}"
    );
    drop(turn);

    client
        .until("CommandList", PROMPT, |e| {
            matches!(e, ServerEvent::CommandList { .. }).then_some(())
        })
        .await;
    client
        .until("WorkspaceRoots", PROMPT, |e| {
            matches!(e, ServerEvent::WorkspaceRoots { .. }).then_some(())
        })
        .await;
}

/// An attach and the detach sent right behind it, mid-turn: the detach waits
/// for the attach instead of failing with "not attached" and leaving the
/// connection attached once the turn ends.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn detach_behind_a_waiting_attach_runs_after_it() {
    let (provider, _) = FnProvider::new(|_, _| text("done"));
    let s = test_session(fake_config(), provider, "regular", "").await;
    let mut client = Client::connect(&s.app);

    let turn = s.handle.lock().await;
    for request in [
        ClientRequest::AttachSession {
            session_id: s.id.clone(),
        },
        ClientRequest::DetachSession {
            session_id: s.id.clone(),
        },
    ] {
        client.send(request).await;
    }
    client.assert_loop_reads().await;
    drop(turn);

    let (_, before_attach) = client
        .until("AttachAccepted", PROMPT, |e| {
            matches!(e, ServerEvent::AttachAccepted { .. }).then_some(())
        })
        .await;
    assert!(
        !before_attach
            .iter()
            .any(|e| matches!(e, ServerEvent::Error { .. })),
        "the detach found the attachment: {before_attach:?}"
    );
    client
        .until("DetachAcknowledged", TEARDOWN, |e| {
            matches!(e, ServerEvent::DetachAcknowledged { .. }).then_some(())
        })
        .await;
    // The detach found the attachment, and it was the session's only
    // client: the session ended with it.
    assert!(
        s.app.get_bus(&s.id).await.is_none(),
        "the connection is detached"
    );
}

/// A connection that closes while its attach waits on a busy session must not
/// leave a writer, or input ownership, behind on the bus.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn closing_the_connection_during_an_attach_leaves_no_writer() {
    let (provider, _) = FnProvider::new(|_, _| text("done"));
    let s = test_session(fake_config(), provider, "regular", "").await;
    let mut client = Client::connect(&s.app);

    let turn = s.handle.lock().await;
    client
        .send(ClientRequest::AttachSession {
            session_id: s.id.clone(),
        })
        .await;
    client.assert_loop_reads().await;
    // EOF: the loop ends and cleans up while the attach still waits.
    client.writer.shutdown().await.expect("close write half");
    tokio::time::sleep(Duration::from_millis(300)).await;
    drop(turn);

    // The connection finishes only when no task holds its channel. A writer
    // left on the bus would hold a clone of it for good.
    tokio::time::timeout(TEARDOWN, client.server)
        .await
        .expect("the connection winds down")
        .expect("connection task");
    // It was the session's only client, and it left: the session ended. A
    // writer left behind would have held it open.
    assert!(
        s.app.get_bus(&s.id).await.is_none(),
        "no writer is left to hold the session"
    );
}

/// A client that made a session for itself cannot close it when it dies, and
/// no one else is attached to it. The daemon closes it with the connection.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_a_connection_asked_to_close_goes_with_the_connection() {
    let (provider, _) = FnProvider::new(|_, _| text("done"));
    let s = test_session(fake_config(), provider, "regular", "").await;
    let mut owner = Client::connect(&s.app);
    owner
        .send(ClientRequest::CloseSessionOnDisconnect {
            session_id: s.id.clone(),
        })
        .await;
    owner.assert_loop_reads().await;
    // Another client's end does not touch it.
    let mut other = Client::connect(&s.app);
    other.assert_loop_reads().await;
    other.writer.shutdown().await.expect("close write half");
    tokio::time::timeout(Duration::from_secs(3), other.server)
        .await
        .expect("the connection winds down")
        .expect("connection task");
    assert!(s.app.get_bus(&s.id).await.is_some(), "still open");

    // The owner dies without a word.
    owner.writer.shutdown().await.expect("close write half");
    tokio::time::timeout(Duration::from_secs(3), owner.server)
        .await
        .expect("the connection winds down")
        .expect("connection task");
    assert!(s.app.get_bus(&s.id).await.is_none(), "closed");
    assert!(s.app.get_session(&s.id).await.is_none());
}

/// A session the client closed itself is not closed twice, and one that is
/// not open cannot be named.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn closing_by_hand_settles_the_close_on_disconnect() {
    let (provider, _) = FnProvider::new(|_, _| text("done"));
    let s = test_session(fake_config(), provider, "regular", "").await;
    let mut client = Client::connect(&s.app);
    client
        .send(ClientRequest::CloseSessionOnDisconnect {
            session_id: "nope".to_string(),
        })
        .await;
    client
        .until("an error", PROMPT, |e| {
            matches!(e, ServerEvent::Error { .. }).then_some(())
        })
        .await;

    client
        .send(ClientRequest::CloseSessionOnDisconnect {
            session_id: s.id.clone(),
        })
        .await;
    client.assert_loop_reads().await;
    client
        .send(ClientRequest::CloseSession {
            session_id: s.id.clone(),
        })
        .await;
    // The close runs in the session's lane, behind the loop.
    let deadline = Instant::now() + PROMPT;
    while s.app.get_bus(&s.id).await.is_some() {
        assert!(Instant::now() < deadline, "closed by hand");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    // The connection has nothing left to close when it ends.
    client.writer.shutdown().await.expect("close write half");
    tokio::time::timeout(Duration::from_secs(3), client.server)
        .await
        .expect("the connection winds down")
        .expect("connection task");
    assert!(s.app.get_bus(&s.id).await.is_none());
}

/// A provider whose responses wait for the test to open the gate, so a child
/// agent run lasts as long as the test wants.
struct GatedProvider {
    gate: Arc<tokio::sync::Notify>,
}

#[async_trait::async_trait]
impl Provider for GatedProvider {
    async fn send(&self, _request: ProviderRequest) -> anyhow::Result<ProviderEventStream> {
        self.gate.notified().await;
        let (tx, rx) = mpsc::unbounded_channel();
        let _ = tx.send(Ok(ProviderEvent::MessageStart));
        let _ = tx.send(Ok(ProviderEvent::TextDelta {
            text: "ack".to_string(),
        }));
        let _ = tx.send(Ok(ProviderEvent::MessageStop {
            stop_reason: StopReason::EndTurn,
            usage: None,
        }));
        Ok(Box::pin(rb_providers::ChannelStream::new(rx)))
    }
}

/// A session with a one-member `duo` team template, over a provider that
/// waits on `gate`.
async fn team_session(gate: &Arc<tokio::sync::Notify>) -> TestSession {
    use rb_agent::agents::{FailurePolicy, TeamPolicy, TeamTemplateDefinition, TeamTemplateMember};

    let provider = Arc::new(GatedProvider { gate: gate.clone() });
    let s = test_session(fake_config(), provider, "regular", "").await;
    register_test_agent(&s.app, &s.id, "worker").await;
    let runtime = s.app.get_runtime(&s.id).await.expect("runtime");
    let registry = runtime.host.agents_registry();
    registry
        .lock()
        .unwrap()
        .register_team_template(TeamTemplateDefinition {
            name: "duo".to_string(),
            label: "duo".to_string(),
            description: None,
            lead: None,
            members: vec![TeamTemplateMember {
                name: None,
                agent: "worker".to_string(),
                count: 1,
            }],
            policy: TeamPolicy {
                concurrency: 1,
                failure: FailurePolicy::FailFast,
                shared_context: true,
            },
            pipeline: None,
        })
        .expect("register template");
    drop(runtime);
    s
}

/// Regression: creating a team with a task ran every member's child agent to
/// completion inline in the loop. Assigning a member to a team did too.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn team_requests_leave_the_loop_reading_while_members_run() {
    let gate = Arc::new(tokio::sync::Notify::new());
    let s = team_session(&gate).await;
    let mut client = Client::connect(&s.app);
    client.attach(&s.id).await;

    // Created without a task, so the member is idle and can be assigned.
    client
        .send(ClientRequest::CreateTeamFromTemplate {
            session_id: s.id.clone(),
            template: "duo".to_string(),
            name: None,
            task: None,
        })
        .await;
    let (team_id, _) = client
        .until("TeamCreated", PROMPT, |e| match e {
            ServerEvent::TeamCreated { team_id, .. } => Some(team_id.clone()),
            _ => None,
        })
        .await;

    client
        .send(ClientRequest::AssignTeamMember {
            team_id: team_id.clone(),
            member: "worker".to_string(),
            task: "ack".to_string(),
        })
        .await;
    let before = client.assert_loop_reads().await;
    assert!(
        !before
            .iter()
            .any(|e| matches!(e, ServerEvent::TeamMemberAssigned { .. })),
        "the member is still running: {before:?}"
    );

    gate.notify_waiters();
    gate.notify_one();
    client
        .until("TeamMemberAssigned", Duration::from_secs(10), |e| {
            matches!(e, ServerEvent::TeamMemberAssigned { .. }).then_some(())
        })
        .await;

    // The same holds for a team created with a task.
    client
        .send(ClientRequest::CreateTeamFromTemplate {
            session_id: s.id.clone(),
            template: "duo".to_string(),
            name: Some("second".to_string()),
            task: Some("ack".to_string()),
        })
        .await;
    client.assert_loop_reads().await;
    gate.notify_one();
    client
        .until("TeamMemberAssigned", Duration::from_secs(10), |e| {
            matches!(e, ServerEvent::TeamMemberAssigned { .. }).then_some(())
        })
        .await;
}

/// Team requests answer in the order they were sent: a `ListTeams` behind a
/// `CreateTeamFromTemplate` that is still running its members sees the team.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn team_requests_answer_in_order() {
    let gate = Arc::new(tokio::sync::Notify::new());
    let s = team_session(&gate).await;
    let mut client = Client::connect(&s.app);
    client.attach(&s.id).await;

    client
        .send(ClientRequest::CreateTeamFromTemplate {
            session_id: s.id.clone(),
            template: "duo".to_string(),
            name: None,
            task: Some("ack".to_string()),
        })
        .await;
    client
        .send(ClientRequest::ListTeams {
            session_id: Some(s.id.clone()),
        })
        .await;
    let before = client.assert_loop_reads().await;
    assert!(
        !before.iter().any(|e| matches!(
            e,
            ServerEvent::TeamList { .. } | ServerEvent::TeamCreated { .. }
        )),
        "the listing waits for the create: {before:?}"
    );

    gate.notify_one();
    let (team_id, _) = client
        .until("TeamCreated", Duration::from_secs(10), |e| match e {
            ServerEvent::TeamCreated { team_id, .. } => Some(team_id.clone()),
            _ => None,
        })
        .await;
    let (teams, _) = client
        .until("TeamList", PROMPT, |e| match e {
            ServerEvent::TeamList { teams } => Some(teams.clone()),
            _ => None,
        })
        .await;
    assert!(
        teams.iter().any(|t| t.id == team_id),
        "the listing includes the new team: {teams:?}"
    );
}

/// Regression: a paused turn emitted `BatchApprovalRequested` before it
/// returned and freed its turn slot, so a client that answered at once could
/// be rejected with "a turn is already in progress". The slow `turn.complete`
/// hook widens the gap the turn spends unwinding.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn approval_request_reaches_clients_after_the_turn_slot_is_free() {
    let (provider, _) = FnProvider::new(|call, _| match call {
        0 => tool_calls(&[(
            "call-echo",
            "shell",
            json!({ "command": "echo hi", "timeout_secs": 30 }),
        )]),
        _ => text("done"),
    });
    let slow_hook = r#"
rb.on("turn.complete", function(ctx)
  local start = os.clock()
  while os.clock() - start < 0.5 do end
end)
"#;
    let s = test_session(fake_config(), provider, "regular", slow_hook).await;
    let mut client = Client::connect(&s.app);
    client.attach(&s.id).await;
    client
        .send(ClientRequest::SendMessage {
            session_id: s.id.clone(),
            content: "go".to_string(),
            mentions: Vec::new(),
            images: Vec::new(),
        })
        .await;
    let (items, _) = client
        .until(
            "BatchApprovalRequested",
            Duration::from_secs(10),
            |e| match e {
                ServerEvent::BatchApprovalRequested { items, .. } => Some(items.clone()),
                _ => None,
            },
        )
        .await;
    assert!(
        s.app.turn_token_for_test(&s.id).is_none(),
        "the paused turn freed its slot before the request went out"
    );

    client
        .send(ClientRequest::BatchApprovalResponse {
            session_id: s.id.clone(),
            decisions: items
                .iter()
                .map(|item| (item.approval_id.clone(), ApprovalDecision::approve_once()))
                .collect(),
        })
        .await;
    let (_, seen) = client
        .until("TurnReady", Duration::from_secs(10), |e| {
            matches!(e, ServerEvent::TurnReady { .. }).then_some(())
        })
        .await;
    assert!(
        !seen.iter().any(|e| matches!(e, ServerEvent::Error { .. })),
        "the approval was accepted: {seen:?}"
    );
}

/// A scripted provider whose subscription-usage fetch waits on a gate the
/// test never opens, like a usage endpoint that is slow or rate-limited.
struct SlowUsageProvider {
    inner: Arc<FnProvider>,
    gate: Arc<tokio::sync::Notify>,
}

#[async_trait::async_trait]
impl Provider for SlowUsageProvider {
    async fn send(&self, request: ProviderRequest) -> anyhow::Result<ProviderEventStream> {
        self.inner.send(request).await
    }

    async fn subscription_usage(&self) -> anyhow::Result<Option<rb_providers::SubscriptionUsage>> {
        self.gate.notified().await;
        Ok(None)
    }
}

/// Regression: the approval request and the free turn slot waited for every
/// clone of the turn's event sender to drop. The subscription-usage fetch
/// each turn detaches holds one, so a slow fetch left the client without its
/// approval prompt, and the session's slot claimed, until the fetch gave up.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_slow_usage_fetch_does_not_hold_the_turn_back() {
    let (inner, _) = FnProvider::new(|call, _| match call {
        0 => tool_calls(&[(
            "call-echo",
            "shell",
            json!({ "command": "echo hi", "timeout_secs": 30 }),
        )]),
        _ => text("done"),
    });
    let gate = Arc::new(tokio::sync::Notify::new());
    let provider = Arc::new(SlowUsageProvider {
        inner,
        gate: gate.clone(),
    });
    let s = test_session(fake_config(), provider, "regular", "").await;
    let mut client = Client::connect(&s.app);
    client.attach(&s.id).await;
    client
        .send(ClientRequest::SendMessage {
            session_id: s.id.clone(),
            content: "go".to_string(),
            mentions: Vec::new(),
            images: Vec::new(),
        })
        .await;
    let (items, _) = client
        .until("BatchApprovalRequested", PROMPT, |e| match e {
            ServerEvent::BatchApprovalRequested { items, .. } => Some(items.clone()),
            _ => None,
        })
        .await;
    assert!(
        s.app.turn_token_for_test(&s.id).is_none(),
        "the paused turn freed its slot"
    );

    // The continuation runs a turn of its own, with its own usage fetch.
    client
        .send(ClientRequest::BatchApprovalResponse {
            session_id: s.id.clone(),
            decisions: items
                .iter()
                .map(|item| (item.approval_id.clone(), ApprovalDecision::approve_once()))
                .collect(),
        })
        .await;
    let (_, seen) = client
        .until("TurnReady", PROMPT, |e| {
            matches!(e, ServerEvent::TurnReady { .. }).then_some(())
        })
        .await;
    assert!(
        !seen.iter().any(|e| matches!(e, ServerEvent::Error { .. })),
        "the approval was accepted: {seen:?}"
    );
    assert!(
        s.app.running_turns() == 0,
        "the finished turn freed its slot"
    );
    let (output, is_error) = s.result_of("call-echo").await;
    assert!(!is_error && output.contains("hi"), "the call ran: {output}");
}

/// A turn that ends while every usage fetch is still open: the next message
/// starts a turn instead of hitting the single-turn guard.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_slow_usage_fetch_does_not_block_the_next_turn() {
    let (inner, _) = FnProvider::new(|_, _| text("done"));
    let gate = Arc::new(tokio::sync::Notify::new());
    let provider = Arc::new(SlowUsageProvider {
        inner,
        gate: gate.clone(),
    });
    let s = test_session(fake_config(), provider, "regular", "").await;
    let mut client = Client::connect(&s.app);
    client.attach(&s.id).await;
    for _ in 0..2 {
        client
            .send(ClientRequest::SendMessage {
                session_id: s.id.clone(),
                content: "go".to_string(),
                mentions: Vec::new(),
                images: Vec::new(),
            })
            .await;
        let (_, seen) = client
            .until("TurnReady", PROMPT, |e| {
                matches!(e, ServerEvent::TurnReady { .. }).then_some(())
            })
            .await;
        assert!(
            !seen.iter().any(|e| matches!(e, ServerEvent::Error { .. })),
            "the turn ran: {seen:?}"
        );
    }
}

/// A lane request whose task panics is answered with an `Error`, and the
/// lane keeps running the requests behind it.
#[tokio::test]
async fn a_panicking_lane_request_is_reported() {
    let (conn_tx, mut conn_rx) = mpsc::unbounded_channel();
    let conn_tx = ConnTx::unbounded(conn_tx);
    let lane = Lane::new(&conn_tx);
    lane.submit(async { panic!("boom") });
    let after = conn_tx.clone();
    lane.submit(async move {
        push(
            &after,
            ServerEvent::Info {
                message: "next".to_string(),
            },
        );
    });
    let mut seen = Vec::new();
    for _ in 0..2 {
        let event = tokio::time::timeout(PROMPT, conn_rx.recv())
            .await
            .expect("an event within the deadline")
            .expect("open channel");
        seen.push(event);
    }
    let seen: Vec<ServerEvent> = seen.iter().flat_map(|m| m.to_server_events()).collect();
    assert!(
        matches!(&seen[0], ServerEvent::Error { message, .. } if message.contains("boom")),
        "the panic is reported: {seen:?}"
    );
    assert!(
        matches!(&seen[1], ServerEvent::Info { message } if message == "next"),
        "the next request still runs: {seen:?}"
    );
}

/// Regression: a session's lane was dropped at `CloseSession`, so a request
/// for the same id sent behind the close ran in a fresh lane, in parallel,
/// and could run before the close it was meant to follow.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn requests_behind_a_close_wait_for_it() {
    let (provider, _) = FnProvider::new(|_, _| text("done"));
    let s = test_session(fake_config(), provider, "regular", "").await;
    let mut client = Client::connect(&s.app);

    // The listing waits on the session lock, and the close queues behind
    // it. It is the load-bearing shape: a request that waits, then the
    // close, then a request the close should have made impossible. The
    // first request is a cheap one (`ListDirs` reads the record), so the
    // wait after the lock drops is the lane's order, not a VM rebuild's
    // wall clock.
    let turn = s.handle.lock().await;
    for request in [
        ClientRequest::ListDirs {
            session_id: s.id.clone(),
        },
        ClientRequest::CloseSession {
            session_id: s.id.clone(),
        },
        ClientRequest::AttachSession {
            session_id: s.id.clone(),
        },
    ] {
        client.send(request).await;
    }
    client.assert_loop_reads().await;
    drop(turn);

    let (accepted, seen) = client
        .until("an answer to the attach", PROMPT, |e| match e {
            ServerEvent::AttachAccepted { .. } => Some(true),
            ServerEvent::AttachRejected { .. } => Some(false),
            _ => None,
        })
        .await;
    assert!(
        !accepted,
        "the attach ran after the close and found no session: {seen:?}"
    );
    assert!(
        seen.iter()
            .any(|e| matches!(e, ServerEvent::WorkspaceRoots { .. })),
        "the listing ran first: {seen:?}"
    );
}

fn saved_session(cwd: &str, first: &str) -> rb_agent::session::SessionRecord {
    use rb_schema::transcript::TranscriptMessage;
    let mut s = rb_agent::session::SessionRecord::new("anthropic", "claude-sonnet-4-5", cwd);
    s.messages.push(TranscriptMessage::user_text(first));
    s.messages.push(TranscriptMessage::assistant_text("answer"));
    s
}

/// The three session-management requests, over the real connection loop:
/// each is answered with its typed event, and the list reflects them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rename_export_and_delete_are_answered_over_the_wire() {
    let app: SharedApp =
        Arc::new(rb_engine_testing::build_engine(fake_config()).expect("build_engine"));
    let cwd = tempfile::tempdir().unwrap();
    let s = saved_session(&cwd.path().to_string_lossy(), "Explain the build");
    app.store().save(&s).await.unwrap();
    let mut client = Client::connect(&app);

    client
        .send(ClientRequest::RenameSession {
            session_id: s.id.clone(),
            title: "Build notes".to_string(),
        })
        .await;
    let (title, _) = client
        .until("SessionRenamed", PROMPT, |e| match e {
            ServerEvent::SessionRenamed { title, .. } => Some(title.clone()),
            _ => None,
        })
        .await;
    assert_eq!(title, "Build notes");

    client
        .send(ClientRequest::ExportSession {
            session_id: s.id.clone(),
            path: None,
            format: rb_schema::session::ExportFormat::Markdown,
        })
        .await;
    let (path, _) = client
        .until("SessionExported", PROMPT, |e| match e {
            ServerEvent::SessionExported { path, .. } => Some(path.clone()),
            _ => None,
        })
        .await;
    let md = std::fs::read_to_string(&path).unwrap();
    assert!(md.starts_with("<!-- rustbucket export -->"), "{md}");
    assert!(md.contains("# Build notes"), "{md}");

    client
        .send(ClientRequest::ListSessions {
            directory: None,
            text: None,
            updated_from: None,
            updated_to: None,
        })
        .await;
    let (sessions, _) = client
        .until("SessionList", PROMPT, |e| match e {
            ServerEvent::SessionList { sessions } => Some(sessions.clone()),
            _ => None,
        })
        .await;
    assert_eq!(sessions.len(), 1);
    assert_eq!(
        sessions[0].title,
        Some(rb_schema::session::SessionTitle::user("Build notes"))
    );
    assert_eq!(sessions[0].preview, "answer");

    client
        .send(ClientRequest::DeleteSession {
            session_id: s.id.clone(),
        })
        .await;
    client
        .until("SessionDeleted", PROMPT, |e| {
            matches!(e, ServerEvent::SessionDeleted { .. }).then_some(())
        })
        .await;
    client
        .send(ClientRequest::ListSessions {
            directory: None,
            text: None,
            updated_from: None,
            updated_to: None,
        })
        .await;
    let (sessions, _) = client
        .until("SessionList", PROMPT, |e| match e {
            ServerEvent::SessionList { sessions } => Some(sessions.clone()),
            _ => None,
        })
        .await;
    assert!(sessions.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_session_list_filters_and_the_export_takes_a_format_over_the_wire() {
    let app: SharedApp =
        Arc::new(rb_engine_testing::build_engine(fake_config()).expect("build_engine"));
    let cwd = tempfile::tempdir().unwrap();
    let cwd = cwd.path().to_string_lossy().into_owned();
    let parser = saved_session(&cwd, "Fix the parser");
    let cache = saved_session(&cwd, "Explain the cache");
    app.store().save(&parser).await.unwrap();
    app.store().save(&cache).await.unwrap();
    let mut client = Client::connect(&app);

    client
        .send(ClientRequest::ListSessions {
            directory: Some(cwd.clone()),
            text: Some("CACHE".to_string()),
            updated_from: None,
            updated_to: None,
        })
        .await;
    let (sessions, _) = client
        .until("SessionList", PROMPT, |e| match e {
            ServerEvent::SessionList { sessions } => Some(sessions.clone()),
            _ => None,
        })
        .await;
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].id, cache.id);
    assert_eq!(sessions[0].first_prompt, "Explain the cache");
    assert_eq!(sessions[0].title, None);

    // A range that holds neither session lists nothing.
    client
        .send(ClientRequest::ListSessions {
            directory: None,
            text: None,
            updated_from: Some(u64::MAX - 1),
            updated_to: None,
        })
        .await;
    let (none, _) = client
        .until("SessionList", PROMPT, |e| match e {
            ServerEvent::SessionList { sessions } => Some(sessions.clone()),
            _ => None,
        })
        .await;
    assert!(none.is_empty());

    client
        .send(ClientRequest::ExportSession {
            session_id: cache.id.clone(),
            path: None,
            format: rb_schema::session::ExportFormat::Jsonl,
        })
        .await;
    let (path, _) = client
        .until("SessionExported", PROMPT, |e| match e {
            ServerEvent::SessionExported { path, .. } => Some(path.clone()),
            _ => None,
        })
        .await;
    assert!(path.ends_with(".jsonl"), "{path}");
    let first = std::fs::read_to_string(&path).unwrap();
    let head: serde_json::Value = serde_json::from_str(first.lines().next().unwrap()).unwrap();
    assert_eq!(head["session"]["id"], cache.id.as_str());
}

/// Deleting a session this connection is attached to closes it first, so
/// the attached client hears `SessionClosed` and then `SessionDeleted`, and
/// the connection keeps no attachment for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deleting_an_attached_session_closes_it_first() {
    let app: SharedApp =
        Arc::new(rb_engine_testing::build_engine(fake_config()).expect("build_engine"));
    let s = saved_session("/work", "hello");
    app.store().save(&s).await.unwrap();
    app.insert_session_for_test(s.clone()).await;
    app.insert_bus_for_test(&s.id, Arc::new(rb_engine::bus::SessionBus::new(&s.id)))
        .await;
    let mut client = Client::connect(&app);
    client.attach(&s.id).await;

    client
        .send(ClientRequest::DeleteSession {
            session_id: s.id.clone(),
        })
        .await;
    let (_, before) = client
        .until("SessionDeleted", PROMPT, |e| {
            matches!(e, ServerEvent::SessionDeleted { .. }).then_some(())
        })
        .await;
    assert!(
        before
            .iter()
            .any(|e| matches!(e, ServerEvent::SessionClosed { .. })),
        "closed before deleted: {before:?}"
    );
    assert!(!app.store().exists(&s.id).await);
    assert!(app.get_session(&s.id).await.is_none());
    client.assert_loop_reads().await;
}

/// A session with a turn in flight is refused with an error, and stays.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delete_is_refused_while_a_turn_runs() {
    let app: SharedApp =
        Arc::new(rb_engine_testing::build_engine(fake_config()).expect("build_engine"));
    let s = saved_session("/work", "hello");
    app.store().save(&s).await.unwrap();
    app.insert_session_for_test(s.clone()).await;
    app.hold_turn_for_test(&s.id.clone(), CancellationToken::new());
    let mut client = Client::connect(&app);

    client
        .send(ClientRequest::DeleteSession {
            session_id: s.id.clone(),
        })
        .await;
    let (message, _) = client
        .until("Error", PROMPT, |e| match e {
            ServerEvent::Error { message, .. } => Some(message.clone()),
            _ => None,
        })
        .await;
    assert!(message.contains("turn is running"), "{message}");
    assert!(app.store().exists(&s.id).await);
}

/// A real turn through the connection loop saves by appending: the log only
/// grows, never holds a `reset`, and loads back as the in-memory session.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_turn_appends_to_the_session_log() {
    let (provider, _) = FnProvider::new(|call, _| text(&format!("reply {call}")));
    let s = test_session(fake_config(), provider, "regular", "").await;
    let store = s.app.store();
    let log = store.log_path(&s.id);
    let mut client = Client::connect(&s.app);
    client.attach(&s.id).await;

    let mut previous = Vec::new();
    for (i, prompt) in ["first question", "second question"]
        .into_iter()
        .enumerate()
    {
        client
            .send(ClientRequest::SendMessage {
                session_id: s.id.clone(),
                content: prompt.to_string(),
                mentions: Vec::new(),
                images: Vec::new(),
            })
            .await;
        client
            .until("TurnReady", Duration::from_secs(10), |e| {
                matches!(e, ServerEvent::TurnReady { .. }).then_some(())
            })
            .await;
        let bytes = std::fs::read(&log).expect("the log exists");
        assert!(
            bytes.starts_with(&previous),
            "turn {i} rewrote bytes the log already held"
        );
        previous = bytes;
    }

    let text = String::from_utf8(previous).unwrap();
    assert!(
        !text.contains("\"t\":\"reset\""),
        "a plain turn never needs a reset:\n{text}"
    );
    let saved = store.peek(&s.id).await.unwrap();
    let live = s.handle.lock().await;
    let ids = |messages: &[rb_schema::transcript::TranscriptMessage]| {
        messages.iter().map(|m| m.id.clone()).collect::<Vec<_>>()
    };
    assert_eq!(ids(&saved.messages), ids(&live.messages));
    assert_eq!(saved.messages.len(), 4);

    let entry = store
        .list()
        .await
        .unwrap()
        .into_iter()
        .find(|e| e.id == s.id)
        .unwrap();
    assert_eq!(entry.first_prompt, "first question");
    assert_eq!(entry.preview, "reply 1");
    assert_eq!(entry.message_count, 4);
}

/// A provider whose every request fails, as a revoked key or a dead network
/// does.
struct FailingProvider;

#[async_trait::async_trait]
impl Provider for FailingProvider {
    async fn send(&self, _request: ProviderRequest) -> anyhow::Result<ProviderEventStream> {
        Err(anyhow::anyhow!("the model is down"))
    }
}

/// Regression: a failed turn announced `TurnReady` before its `Error`, so a
/// client that took `TurnReady` for the end of the turn (`rustbucket run`)
/// finished before it learned the turn failed and reported success.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_turns_error_arrives_before_its_turn_ready() {
    let s = test_session(fake_config(), Arc::new(FailingProvider), "regular", "").await;
    let mut client = Client::connect(&s.app);
    client.attach(&s.id).await;

    client
        .send(ClientRequest::SendMessage {
            session_id: s.id.clone(),
            content: "go".to_string(),
            mentions: Vec::new(),
            images: Vec::new(),
        })
        .await;
    let (_, before_ready) = client
        .until("TurnReady", PROMPT, |e| {
            matches!(e, ServerEvent::TurnReady { .. }).then_some(())
        })
        .await;

    assert!(
        before_ready.iter().any(|e| matches!(
            e,
            ServerEvent::Error { message, .. } if message.contains("the model is down")
        )),
        "the error must come first: {before_ready:?}"
    );
}

/// Protocol 2 on the wire: every stream event carries the envelope, `seq`
/// rises, a turn's events name the turn, and a tool's output crosses once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tool_result_crosses_the_wire_once_inside_the_envelope() {
    let (provider, _) = FnProvider::new(|call, _| match call {
        0 => tool_calls(&[("r1", "read_file", json!({ "path": "note.txt" }))]),
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "dangerous", "").await;
    std::fs::write(s.work.join("note.txt"), "MARKER-7f3a\n").unwrap();
    let mut client = Client::connect(&s.app);
    client.attach(&s.id).await;
    client
        .send(ClientRequest::SendMessage {
            session_id: s.id.clone(),
            content: "read it".into(),
            mentions: Vec::new(),
            images: Vec::new(),
        })
        .await;
    client
        .until("TurnReady", Duration::from_secs(10), |e| {
            matches!(e, ServerEvent::TurnReady { .. }).then_some(())
        })
        .await;

    let carrying: Vec<&String> = client
        .raw
        .iter()
        .filter(|line| line.contains("MARKER-7f3a"))
        .collect();
    assert_eq!(carrying.len(), 1, "{carrying:#?}");
    assert!(
        carrying[0].contains("\"type\":\"tool_result\""),
        "{}",
        carrying[0]
    );

    // The socket's lines name the session in the header alone, and the turn
    // only on the event that starts it.
    let events: Vec<&String> = client
        .raw
        .iter()
        .filter(|line| line.starts_with(r#"{"kind":"event""#))
        .collect();
    let headers = client
        .raw
        .iter()
        .filter(|line| line.starts_with(r#"{"kind":"stream""#))
        .count();
    assert_eq!(headers, 1);
    let naming_a_turn = events
        .iter()
        .filter(|line| line.contains("turn_id"))
        .count();
    assert_eq!(naming_a_turn, 1, "{events:#?}");
    assert!(
        events
            .iter()
            .filter(|line| line.contains(r#""type":"text_delta""#))
            .all(|line| !line.contains(&s.id)),
        "{events:#?}"
    );

    let stream = client.stream();
    assert!(stream.len() > 5, "{stream:?}");
    let turn = stream[0]
        .turn_id
        .clone()
        .expect("a turn event names its turn");
    for (before, after) in stream.iter().zip(stream.iter().skip(1)) {
        assert!(after.seq > before.seq, "{} then {}", before.seq, after.seq);
    }
    for event in &stream {
        assert_eq!(event.v, rb_ipc::EVENT_VERSION);
        assert_eq!(event.session_id, s.id);
        assert_eq!(event.ts.is_none(), event.event.is_delta(), "{event:?}");
        assert_eq!(event.turn_id.as_ref(), Some(&turn));
    }
}

/// A client of another protocol is told so and hung up on: one that says
/// hello with another version (2 cannot read the stream's short lines), and
/// one that opens with a protocol 1 request, which gets the refusal in the
/// shape it reads.
#[tokio::test]
async fn a_client_of_another_protocol_is_refused() {
    let (provider, _) = FnProvider::new(|_, _| text("unused"));
    let s = test_session(fake_config(), provider, "regular", "").await;
    for (first, refusal_shape) in [
        (
            r#"{"kind":"hello","protocol":99,"client":"future"}"#,
            "push",
        ),
        (r#"{"kind":"hello","protocol":3,"client":"older"}"#, "push"),
        (r#""GetVersion""#, "protocol 1"),
    ] {
        let mut client = Client::connect(&s.app);
        client
            .writer
            .write_all(format!("{first}\n").as_bytes())
            .await
            .unwrap();
        let line = tokio::time::timeout(PROMPT, client.lines.next_line())
            .await
            .expect("an answer")
            .unwrap()
            .expect("a line");
        let message = match refusal_shape {
            "push" => match serde_json::from_str(&line).unwrap() {
                ServerMessage::Push {
                    event: ServerEvent::Error { message, .. },
                } => message,
                other => panic!("expected a pushed Error, got {other:?}"),
            },
            _ => match serde_json::from_str(&line).unwrap() {
                ServerEvent::Error { message, .. } => message,
                other => panic!("expected an Error, got {other:?}"),
            },
        };
        let ours = format!("protocol {}", rb_ipc::PROTOCOL_VERSION);
        assert!(message.contains(&ours), "{message}");
        let end = tokio::time::timeout(PROMPT, client.lines.next_line())
            .await
            .expect("the daemon hangs up");
        assert!(matches!(end, Ok(None)), "{end:?}");
    }
}

/// A connection that lost the stream subscribes with the last `seq` it saw
/// and gets the events since, ahead of the answer, with no transcript. A
/// `seq` the session no longer holds gets the transcript.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subscribe_replays_the_events_after_the_seq_it_names() {
    let (provider, _) = FnProvider::new(|call, _| text(&format!("reply {call}")));
    let s = test_session(fake_config(), provider, "regular", "").await;
    let mut first = Client::connect(&s.app);
    first.attach(&s.id).await;
    first
        .send(ClientRequest::SendMessage {
            session_id: s.id.clone(),
            content: "hello".into(),
            mentions: Vec::new(),
            images: Vec::new(),
        })
        .await;
    first
        .until("TurnReady", Duration::from_secs(10), |e| {
            matches!(e, ServerEvent::TurnReady { .. }).then_some(())
        })
        .await;
    let stream = first.stream();
    let seen = stream[1].seq;
    let missed: Vec<u64> = stream.iter().skip(2).map(|e| e.seq).collect();
    assert!(!missed.is_empty());

    let mut second = Client::connect(&s.app);
    second
        .send(ClientRequest::Subscribe {
            session_id: s.id.clone(),
            from_seq: Some(seen),
        })
        .await;
    let (answer, before) = second
        .until("Subscribed", PROMPT, |e| match e {
            ServerEvent::Subscribed {
                replayed,
                transcript,
                last_seq,
                ..
            } => Some((*replayed, transcript.len(), *last_seq)),
            _ => None,
        })
        .await;
    assert_eq!(answer, (true, 0, *missed.last().unwrap()));
    assert!(!before.is_empty());
    let got: Vec<u64> = second.stream().iter().map(|e| e.seq).collect();
    assert_eq!(got, missed);

    let mut third = Client::connect(&s.app);
    third
        .send(ClientRequest::Subscribe {
            session_id: s.id.clone(),
            from_seq: Some((7u64 << 32) + 1),
        })
        .await;
    let ((replayed, transcript), _) = third
        .until("Subscribed", PROMPT, |e| match e {
            ServerEvent::Subscribed {
                replayed,
                transcript,
                ..
            } => Some((*replayed, transcript.len())),
            _ => None,
        })
        .await;
    assert!(!replayed);
    assert_eq!(transcript, 2, "the user message and the reply");
    assert!(third.stream().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subscribe_cursor_replays_pending_approval_before_locked_metadata_ack() {
    let (provider, _) = FnProvider::new(|_, _| {
        tool_calls(&[("review", "shell", json!({"command": "echo review"}))])
    });
    let s = test_session(fake_config(), provider, "regular", "").await;
    let mut owner = Client::connect(&s.app);
    owner.attach(&s.id).await;
    let cursor = s.app.get_bus(&s.id).await.unwrap().last_seq();
    owner
        .send(ClientRequest::SendMessage {
            session_id: s.id.clone(),
            content: "go".into(),
            mentions: vec![],
            images: vec![],
        })
        .await;
    let (expected, _) = owner
        .until("approval", PROMPT, |event| match event {
            ServerEvent::BatchApprovalRequested { items, .. } => Some(items.clone()),
            _ => None,
        })
        .await;
    let held = s.handle.lock().await;
    let mut observer = Client::connect(&s.app);
    observer
        .send(ClientRequest::Subscribe {
            session_id: s.id.clone(),
            from_seq: Some(cursor),
        })
        .await;
    let (items, before) = observer
        .until(
            "replayed approval before acknowledgement",
            PROMPT,
            |event| match event {
                ServerEvent::BatchApprovalRequested { items, .. } => Some(items.clone()),
                _ => None,
            },
        )
        .await;
    assert_eq!(items[0].approval_id, expected[0].approval_id);
    assert!(
        !before
            .iter()
            .any(|event| matches!(event, ServerEvent::Subscribed { .. }))
    );
    let before = observer.assert_loop_reads().await;
    assert!(
        !before
            .iter()
            .any(|event| matches!(event, ServerEvent::Subscribed { .. }))
    );
    drop(held);
    observer
        .until("metadata acknowledgement", PROMPT, |event| {
            matches!(
                event,
                ServerEvent::Subscribed {
                    replayed: true,
                    is_input_owner: false,
                    ..
                }
            )
            .then_some(())
        })
        .await;
}

/// Attach and both subscription paths carry the runtime's current mode with
/// the same revision as a change, without inventing a new publication.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn attach_and_subscribe_snapshot_runtime_mode_and_stamp() {
    let (provider, _) = FnProvider::new(|_, _| text("reply"));
    let s = test_session(fake_config(), provider, "regular", "").await;
    s.app.store().save(&*s.handle.lock().await).await.unwrap();
    let changed = s
        .app
        .set_permission_mode(&s.id, "plan".into())
        .await
        .unwrap();
    let ServerEvent::PermissionModeChanged {
        mode_stamp: Some(expected),
        ..
    } = &changed[0]
    else {
        panic!("stamped change expected");
    };
    // Each client stays: the session ends when its last client leaves.
    let mut clients = Vec::new();
    for subscribe in [None, Some(None), Some(Some(0))] {
        let mut client = Client::connect(&s.app);
        let request = match subscribe {
            None => ClientRequest::AttachSession {
                session_id: s.id.clone(),
            },
            Some(from_seq) => ClientRequest::Subscribe {
                session_id: s.id.clone(),
                from_seq,
            },
        };
        client.send(request).await;
        let ((mode, stamp), _) = client
            .until("mode snapshot", PROMPT, |event| match event {
                ServerEvent::AttachAccepted {
                    permission_mode,
                    mode_stamp,
                    ..
                }
                | ServerEvent::Subscribed {
                    permission_mode,
                    mode_stamp,
                    ..
                } => Some((permission_mode.clone(), mode_stamp.clone())),
                _ => None,
            })
            .await;
        assert_eq!(mode.as_deref(), Some("plan"));
        assert_eq!(stamp.as_ref(), Some(expected));
        clients.push(client);
    }
    assert_eq!(
        s.app.permission_mode_snapshot(&s.id).await,
        Some(("plan".into(), expected.clone()))
    );
}

async fn say(client: &mut Client, session_id: &str, prompt: &str) {
    client
        .send(ClientRequest::SendMessage {
            session_id: session_id.to_string(),
            content: prompt.to_string(),
            mentions: Vec::new(),
            images: Vec::new(),
        })
        .await;
    client
        .until("TurnReady", Duration::from_secs(10), |e| {
            matches!(e, ServerEvent::TurnReady { .. }).then_some(())
        })
        .await;
}

/// A long transcript comes as its newest part, and a client pages back to the
/// start with `LoadTranscript`: it ends holding every message once, in order.
/// While a turn holds the record the pages come from the log, so a client
/// that scrolls up mid-turn is answered at once. A page asked for before a
/// message the transcript no longer has is answered as missing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_pages_back_to_the_start_of_a_long_transcript() {
    use rb_schema::transcript::TranscriptMessage;
    let (provider, _) = FnProvider::new(|_, _| text("done"));
    let s = test_session(fake_config(), provider, "regular", "").await;
    {
        let mut record = s.handle.lock().await;
        for n in 0..120 {
            record.messages.push(TranscriptMessage::user_text(format!(
                "message {n} {}",
                "x".repeat(4000)
            )));
        }
        s.app.session_log().save(&record).await.expect("save");
    }
    let whole = s.handle.lock().await.messages.clone();

    let mut client = Client::connect(&s.app);
    client
        .send(ClientRequest::AttachSession {
            session_id: s.id.clone(),
        })
        .await;
    let ((mut held, mut earlier), _) = client
        .until("AttachAccepted", PROMPT, |e| match e {
            ServerEvent::AttachAccepted {
                transcript,
                earlier,
                ..
            } => Some((transcript.clone(), *earlier)),
            _ => None,
        })
        .await;
    assert!(earlier > 0, "a long transcript is not sent whole");
    assert_eq!(held[..], whole[earlier..]);

    let mut turn = Some(s.handle.lock().await);
    let mut pages = 0;
    while earlier > 0 {
        client
            .send(ClientRequest::LoadTranscript {
                session_id: s.id.clone(),
                before: held[0].id.clone(),
                max_bytes: Some(40_000),
            })
            .await;
        let ((page, before), _) = client
            .until("TranscriptPage", PROMPT, |e| match e {
                ServerEvent::TranscriptPage {
                    messages,
                    earlier,
                    missing: false,
                    ..
                } => Some((messages.clone(), *earlier)),
                _ => None,
            })
            .await;
        assert_eq!(before + page.len(), earlier, "pages meet");
        earlier = before;
        held.splice(0..0, page);
        pages += 1;
        // Half the pages while a turn holds the record, half after.
        if pages == 3 {
            turn = None;
        }
    }
    drop(turn);
    assert!(pages > 3, "{pages} pages");
    assert_eq!(held, whole);

    client
        .send(ClientRequest::LoadTranscript {
            session_id: s.id.clone(),
            before: "not-a-message".into(),
            max_bytes: None,
        })
        .await;
    let (missing, _) = client
        .until("TranscriptPage", PROMPT, |e| match e {
            ServerEvent::TranscriptPage {
                missing, messages, ..
            } => Some(*missing && messages.is_empty()),
            _ => None,
        })
        .await;
    assert!(missing);
}

/// The owner lists the turns and rewinds. Every attached client, the
/// observer too, gets the new state on the session's stream, and a client
/// that resumes the stream from before the rewind gets it in order. The
/// observer's own request is refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rewind_reaches_every_client_and_only_the_owner_may_ask() {
    let (provider, _) = FnProvider::new(|call, _| text(&format!("reply {call}")));
    let s = test_session(fake_config(), provider, "regular", "").await;
    let mut owner = Client::connect(&s.app);
    owner.attach(&s.id).await;
    let mut observer = Client::connect(&s.app);
    observer.attach(&s.id).await;
    for prompt in ["one", "two", "three"] {
        say(&mut owner, &s.id, prompt).await;
    }

    owner
        .send(ClientRequest::ListTurns {
            session_id: s.id.clone(),
        })
        .await;
    let ((revision, turns), _) = owner
        .until("TurnList", PROMPT, |e| match e {
            ServerEvent::TurnList {
                revision, turns, ..
            } => Some((*revision, turns.clone())),
            _ => None,
        })
        .await;
    assert_eq!(turns.len(), 3);
    assert_eq!(turns[1].preview, "two");
    let seen = owner.stream().last().unwrap().seq;

    observer
        .send(ClientRequest::RewindSession {
            session_id: s.id.clone(),
            message_id: turns[1].message_id.clone(),
            expected_revision: revision,
            restore: rb_ipc::SnapshotRestore::Conversation,
        })
        .await;
    let (reason, _) = observer
        .until("HistoryRefused", PROMPT, |e| match e {
            ServerEvent::HistoryRefused { reason, .. } => Some(*reason),
            _ => None,
        })
        .await;
    assert_eq!(reason, rb_ipc::HistoryRefusal::NotOwner);

    owner
        .send(ClientRequest::RewindSession {
            session_id: s.id.clone(),
            message_id: turns[1].message_id.clone(),
            expected_revision: revision,
            restore: rb_ipc::SnapshotRestore::Conversation,
        })
        .await;
    for client in [&mut owner, &mut observer] {
        let ((count, removed), _) = client
            .until("SessionRewound", PROMPT, |e| match e {
                ServerEvent::SessionRewound {
                    messages,
                    removed_messages,
                    ..
                } => Some((messages.len(), *removed_messages)),
                _ => None,
            })
            .await;
        assert_eq!((count, removed), (2, 4));
    }

    // A client that was away since before the rewind replays it in order.
    let mut late = Client::connect(&s.app);
    late.send(ClientRequest::Subscribe {
        session_id: s.id.clone(),
        from_seq: Some(seen),
    })
    .await;
    late.until("SessionRewound", PROMPT, |e| {
        matches!(e, ServerEvent::SessionRewound { .. }).then_some(())
    })
    .await;
    assert_eq!(s.handle.lock().await.messages.len(), 2);
}

/// `ForkSession` answers over the wire, and the fork opens like any saved
/// session.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_fork_is_answered_and_can_be_listed() {
    let (provider, _) = FnProvider::new(|call, _| text(&format!("reply {call}")));
    let s = test_session(fake_config(), provider, "regular", "").await;
    let mut client = Client::connect(&s.app);
    client.attach(&s.id).await;
    say(&mut client, &s.id, "one").await;
    say(&mut client, &s.id, "two").await;

    client
        .send(ClientRequest::ForkSession {
            session_id: s.id.clone(),
            message_id: None,
            expected_revision: None,
        })
        .await;
    let (fork_id, _) = client
        .until("SessionForked", PROMPT, |e| match e {
            ServerEvent::SessionForked { session_id, .. } => Some(session_id.clone()),
            _ => None,
        })
        .await;
    client
        .send(ClientRequest::ListSessions {
            directory: None,
            text: None,
            updated_from: None,
            updated_to: None,
        })
        .await;
    let (forked_from, _) = client
        .until("SessionList", PROMPT, |e| match e {
            ServerEvent::SessionList { sessions } => sessions
                .iter()
                .find(|x| x.id == fork_id)
                .map(|x| x.forked_from.clone()),
            _ => None,
        })
        .await;
    assert_eq!(forked_from.as_deref(), Some(s.id.as_str()));
}

/// A provider that starts an answer and then goes quiet, so a turn ends only
/// when it is cancelled.
struct QuietProvider {
    held: Arc<std::sync::Mutex<Vec<mpsc::UnboundedSender<anyhow::Result<ProviderEvent>>>>>,
}

#[async_trait::async_trait]
impl Provider for QuietProvider {
    async fn send(&self, _request: ProviderRequest) -> anyhow::Result<ProviderEventStream> {
        let (tx, rx) = mpsc::unbounded_channel();
        let _ = tx.send(Ok(ProviderEvent::MessageStart));
        let _ = tx.send(Ok(ProviderEvent::TextDelta {
            text: "thinking".to_string(),
        }));
        // The channel stays open, so the stream never ends by itself.
        self.held.lock().unwrap().push(tx);
        Ok(Box::pin(rb_providers::ChannelStream::new(rx)))
    }
}

/// Regression: the daemon raised the cancel token before it announced the
/// cancel. A turn that unwinds at once could announce its end first, so a
/// client saw `TurnReady` and then `TurnCancelled`, and the turn's result,
/// built when it ended, did not say it was cancelled.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cancel_is_announced_before_the_turn_it_stops_ends() {
    let held = Arc::new(std::sync::Mutex::new(Vec::new()));
    let s = test_session(
        fake_config(),
        Arc::new(QuietProvider { held: held.clone() }),
        "regular",
        "",
    )
    .await;
    let mut client = Client::connect(&s.app);
    client.attach(&s.id).await;

    for round in 0..40 {
        client
            .send(ClientRequest::SendMessage {
                session_id: s.id.clone(),
                content: format!("go {round}"),
                mentions: Vec::new(),
                images: Vec::new(),
            })
            .await;
        client
            .until("the answer starts", Duration::from_secs(10), |e| {
                matches!(e, ServerEvent::AssistantTextDelta { .. }).then_some(())
            })
            .await;
        client
            .send(ClientRequest::CancelTurn {
                session_id: s.id.clone(),
            })
            .await;
        let (_, before_ready) = client
            .until("TurnReady", Duration::from_secs(10), |e| {
                matches!(e, ServerEvent::TurnReady { .. }).then_some(())
            })
            .await;
        assert!(
            before_ready
                .iter()
                .any(|e| matches!(e, ServerEvent::TurnCancelled { .. })),
            "round {round}: the cancel came after the turn ended: {before_ready:?}"
        );
    }

    // And the result says so, once per turn.
    let results: Vec<_> = client
        .stream()
        .into_iter()
        .filter_map(|e| match e.event {
            rb_ipc::stream::Event::Result(result) => Some(result),
            _ => None,
        })
        .collect();
    assert_eq!(results.len(), 40);
    assert!(
        results
            .iter()
            .all(|r| r.subtype == rb_ipc::stream::ResultSubtype::Cancelled),
        "{results:?}"
    );
}

// ---------------------------------------------------------------------------
// Steering: SubmitInput and the queue requests over the connection
// ---------------------------------------------------------------------------

fn submit_input(
    s: &TestSession,
    text: &str,
    delivery: rb_ipc::Delivery,
    id: &str,
) -> ClientRequest {
    ClientRequest::SubmitInput {
        diagrams: None,
        session_id: s.id.clone(),
        content: text.to_string(),
        mentions: Vec::new(),
        images: Vec::new(),
        delivery,
        client_msg_id: id.to_string(),
    }
}

/// A turn whose first call holds until `gate` exists, and that says when it
/// started.
fn gated_provider(
    started: &std::path::Path,
    gate: &std::path::Path,
) -> (Arc<FnProvider>, Arc<std::sync::Mutex<Vec<ProviderRequest>>>) {
    let command = format!(
        "touch {}; until [ -e {} ]; do sleep 0.02; done",
        started.display(),
        gate.display()
    );
    FnProvider::new(move |call, _| match call {
        0 => tool_calls(&[("call-1", "shell", json!({ "command": command }))]),
        _ => text("done"),
    })
}

fn scratch_dir() -> std::path::PathBuf {
    rb_engine_testing::scratch_dir()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_steer_is_admitted_while_the_turn_runs_and_joins_it() {
    use rb_ipc::{Admission, Delivery};
    let dir = scratch_dir();
    let (started, gate) = (dir.join("started"), dir.join("gate"));
    let (provider, requests) = gated_provider(&started, &gate);
    let s = test_session(fake_config(), provider, "dangerous", "").await;
    let mut client = Client::connect(&s.app);
    client.attach(&s.id).await;

    client
        .send(submit_input(&s, "go", Delivery::Steer, "m1"))
        .await;
    let (admitted, _) = client
        .until("InputAdmitted", PROMPT, |e| match e {
            ServerEvent::InputAdmitted { outcome, seq, .. } => Some((*outcome, *seq)),
            _ => None,
        })
        .await;
    assert_eq!(admitted, (Admission::Started, 1));
    wait_for_file(&started).await;

    // The loop reads while the turn runs, and the steer is answered at once.
    client
        .send(submit_input(&s, "use tabs", Delivery::Steer, "m2"))
        .await;
    let (admitted, skipped) = client
        .until("InputAdmitted", PROMPT, |e| match e {
            ServerEvent::InputAdmitted { outcome, seq, .. } => Some((*outcome, *seq)),
            _ => None,
        })
        .await;
    assert_eq!(admitted, (Admission::Pending, 2));
    // The queue went to every client of the session, before the reply.
    let items = skipped
        .iter()
        .find_map(|e| match e {
            ServerEvent::InputQueue { items, .. } if !items.is_empty() => Some(items.clone()),
            _ => None,
        })
        .expect("a queue snapshot with the steer");
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].text, "use tabs");
    assert_eq!(items[0].from, "test", "the sender is the name from Hello");

    std::fs::write(&gate, "").unwrap();
    let (_, seen) = client
        .until("InputDelivered", Duration::from_secs(10), |e| match e {
            ServerEvent::InputDelivered {
                client_msg_id,
                starts_turn,
                ..
            } if client_msg_id == "m2" => Some(*starts_turn),
            _ => None,
        })
        .await;
    drop(seen);
    client
        .until("TurnReady", Duration::from_secs(10), |e| {
            matches!(e, ServerEvent::TurnReady { .. }).then_some(())
        })
        .await;
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    let last_user = requests[1]
        .messages
        .iter()
        .rev()
        .find(|m| m.role == rb_schema::transcript::Role::User)
        .unwrap();
    assert!(matches!(
        &last_user.content[0],
        rb_schema::transcript::ContentBlock::Text { text } if text == "use tabs"
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_the_owner_submits_input_and_every_client_sees_the_queue() {
    use rb_ipc::Delivery;
    let (provider, _requests) = FnProvider::new(|_, _| text("done"));
    let s = test_session(fake_config(), provider, "dangerous", "").await;
    let mut owner = Client::connect(&s.app);
    owner.attach(&s.id).await;
    let mut observer = Client::connect(&s.app);
    observer.attach(&s.id).await;

    // A tool approval waits, so what is sent waits too.
    s.app.pending_approvals().lock().await.insert(
        "ap-1".to_string(),
        rb_engine::PendingApproval {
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
    owner
        .send(submit_input(&s, "later", Delivery::Queue, "m2"))
        .await;
    owner
        .until("InputAdmitted", PROMPT, |e| {
            matches!(e, ServerEvent::InputAdmitted { client_msg_id, .. } if client_msg_id == "m2")
                .then_some(())
        })
        .await;

    // The observer was told as the owner was.
    let (items, _) = observer
        .until("InputQueue", PROMPT, |e| match e {
            ServerEvent::InputQueue { items, .. } if !items.is_empty() => Some(items.clone()),
            _ => None,
        })
        .await;
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].client_msg_id, "m2");

    for request in [
        submit_input(&s, "sneaky", Delivery::Interrupt, "x1"),
        ClientRequest::RemoveQueued {
            session_id: s.id.clone(),
            client_msg_id: "m2".to_string(),
        },
        ClientRequest::EditQueued {
            session_id: s.id.clone(),
            client_msg_id: "m2".to_string(),
            content: "changed".to_string(),
            mentions: Vec::new(),
            images: Vec::new(),
        },
        ClientRequest::RunQueue {
            session_id: s.id.clone(),
        },
        ClientRequest::InterruptForQueue {
            session_id: s.id.clone(),
            transition_id: None,
        },
    ] {
        let is_submission = matches!(&request, ClientRequest::SubmitInput { .. });
        observer.send(request).await;
        let (message, _) = observer
            .until("input refusal", PROMPT, |e| match (is_submission, e) {
                (
                    true,
                    ServerEvent::InputRejected {
                        session_id,
                        client_msg_id,
                        message,
                    },
                ) => {
                    assert_eq!(session_id, &s.id);
                    assert_eq!(client_msg_id, "x1");
                    Some(message.clone())
                }
                (false, ServerEvent::Error { message, .. }) => Some(message.clone()),
                _ => None,
            })
            .await;
        assert!(message.contains("read-only"), "{message}");
    }
    // Reading the queue is for anyone attached.
    observer
        .send(ClientRequest::ListQueue {
            session_id: s.id.clone(),
        })
        .await;
    let (items, _) = observer
        .until("InputQueue", PROMPT, |e| match e {
            ServerEvent::InputQueue { items, .. } => Some(items.clone()),
            _ => None,
        })
        .await;
    assert_eq!(items.len(), 1, "nothing the observer sent changed it");

    // A client that attaches later starts from the queue: no stream replays it.
    let mut late = Client::connect(&s.app);
    late.send(ClientRequest::AttachSession {
        session_id: s.id.clone(),
    })
    .await;
    let (_, seen) = late
        .until("AttachAccepted", PROMPT, |e| {
            matches!(e, ServerEvent::AttachAccepted { .. }).then_some(())
        })
        .await;
    drop(seen);
    let (items, _) = late
        .until("InputQueue", PROMPT, |e| match e {
            ServerEvent::InputQueue { items, .. } => Some(items.clone()),
            _ => None,
        })
        .await;
    assert_eq!(items.len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn escape_in_input_lane_follows_submissions_and_delivers_the_oldest_once() {
    use rb_ipc::Delivery;
    let dir = scratch_dir();
    let (started, gate) = (dir.join("started"), dir.join("gate"));
    let (provider, requests) = gated_provider(&started, &gate);
    let s = test_session(fake_config(), provider, "dangerous", "").await;
    let mut client = Client::connect(&s.app);
    client.attach(&s.id).await;
    client
        .send(submit_input(&s, "go", Delivery::Steer, "m1"))
        .await;
    wait_for_file(&started).await;
    client
        .send(submit_input(&s, "one", Delivery::Queue, "q1"))
        .await;
    client
        .send(submit_input(&s, "two", Delivery::Queue, "q2"))
        .await;
    client
        .send(ClientRequest::InterruptForQueue {
            session_id: s.id.clone(),
            transition_id: None,
        })
        .await;
    let (first, _) = client
        .until("InputDelivered", PROMPT, |e| match e {
            ServerEvent::InputDelivered { client_msg_id, .. } if client_msg_id == "q1" => {
                Some(client_msg_id.clone())
            }
            _ => None,
        })
        .await;
    assert_eq!(first, "q1");
    let (second, _) = client
        .until("InputDelivered", PROMPT, |e| match e {
            ServerEvent::InputDelivered { client_msg_id, .. } if client_msg_id == "q2" => {
                Some(client_msg_id.clone())
            }
            _ => None,
        })
        .await;
    assert_eq!(second, "q2");
    client
        .until("TurnReady", PROMPT, |e| {
            matches!(e, ServerEvent::TurnReady { .. }).then_some(())
        })
        .await;
    assert!(!gate.exists(), "the gated tool was interrupted");
    assert_eq!(requests.lock().unwrap().len(), 3);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rejected_submission_returns_its_session_and_message_id() {
    use rb_ipc::Delivery;
    let (provider, requests) = FnProvider::new(|_, _| text("unused"));
    let s = test_session(fake_config(), provider, "regular", "").await;
    let mut client = Client::connect(&s.app);
    client.attach(&s.id).await;
    let id = "x".repeat(129);
    client
        .send(submit_input(&s, "not admitted", Delivery::Queue, &id))
        .await;
    let (message, _) = client
        .until("InputRejected", PROMPT, |event| match event {
            ServerEvent::InputRejected {
                session_id,
                client_msg_id,
                message,
            } if session_id == &s.id && client_msg_id == &id => Some(message.clone()),
            _ => None,
        })
        .await;
    assert!(message.contains("client_msg_id"), "{message}");
    assert!(s.app.queued_inputs(&s.id).is_empty());
    assert!(requests.lock().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn messages_sent_in_a_burst_are_admitted_in_the_order_sent() {
    use rb_ipc::Delivery;
    let dir = scratch_dir();
    let (started, gate) = (dir.join("started"), dir.join("gate"));
    let (provider, _requests) = gated_provider(&started, &gate);
    let s = test_session(fake_config(), provider, "dangerous", "").await;
    let mut client = Client::connect(&s.app);
    client.attach(&s.id).await;
    client
        .send(submit_input(&s, "go", Delivery::Steer, "m1"))
        .await;
    wait_for_file(&started).await;

    for n in 0..12 {
        client
            .send(submit_input(
                &s,
                &format!("message {n}"),
                Delivery::Queue,
                &format!("q{n}"),
            ))
            .await;
    }
    let mut seqs = Vec::new();
    while seqs.len() < 12 {
        let (seq, _) = client
            .until("InputAdmitted", PROMPT, |e| match e {
                ServerEvent::InputAdmitted {
                    client_msg_id, seq, ..
                } if client_msg_id.starts_with('q') => Some(*seq),
                _ => None,
            })
            .await;
        seqs.push(seq);
    }
    assert!(seqs.windows(2).all(|w| w[0] < w[1]), "{seqs:?}");
    let texts: Vec<String> = s
        .app
        .queued_inputs(&s.id)
        .into_iter()
        .map(|i| i.text)
        .collect();
    let expected: Vec<String> = (0..12).map(|n| format!("message {n}")).collect();
    assert_eq!(texts, expected);
    std::fs::write(&gate, "").unwrap();
    client
        .send(ClientRequest::CancelTurn {
            session_id: s.id.clone(),
        })
        .await;
}

/// `TurnCancelled` reaches a client before the `TurnReady` of the turn it
/// cancelled, however soon that turn ends after the cancel signal.
///
/// Regression: the signal went out first. A turn that ended at once could
/// send `TurnReady` ahead of `TurnCancelled`, and a client that waits for
/// `TurnCancelled` and then `TurnReady` waited for good.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn turn_cancelled_comes_before_the_cancelled_turns_turn_ready() {
    let (provider, _) = FnProvider::new(|_, _| text("unused"));
    let dir = tempfile::tempdir().unwrap();
    let config =
        rb_engine_testing::fake_config_in(dir.path(), &["anthropic", "zai", "openai-chatgpt"]);
    let s = test_session(config, provider, "regular", "").await;
    let mut client = Client::connect(&s.app);
    client.attach(&s.id).await;
    let bus = s.app.get_bus(&s.id).await.expect("the session's bus");

    for _ in 0..200 {
        // A turn that ends the moment it is cancelled.
        let cancel = CancellationToken::new();
        s.app.hold_turn_for_test(&s.id.clone(), cancel.clone());
        let turn = tokio::spawn({
            let (app, bus, id) = (s.app.clone(), bus.clone(), s.id.clone());
            async move {
                cancel.cancelled().await;
                bus.send(ServerEvent::TurnReady {
                    session_id: id.clone(),
                });
                app.free_turn_for_test(&id);
            }
        });

        client
            .send(ClientRequest::CancelTurn {
                session_id: s.id.clone(),
            })
            .await;
        let (first, _) = client
            .until("the end of the turn", PROMPT, |e| match e {
                ServerEvent::TurnCancelled { .. } => Some("TurnCancelled"),
                ServerEvent::TurnReady { .. } => Some("TurnReady"),
                _ => None,
            })
            .await;
        assert_eq!(first, "TurnCancelled");
        client
            .until("TurnReady", PROMPT, |e| {
                matches!(e, ServerEvent::TurnReady { .. }).then_some(())
            })
            .await;
        turn.await.expect("the turn ends");
    }
}

/// `RunCommand` on the real loop: a command holds the session's turn slot, so
/// a message sent meanwhile is refused and `CancelTurn` stops the command.
/// A command that asks for no turn frees the slot, and one that asks for a
/// turn runs it in the slot it holds.
mod run_command {
    use super::*;

    const COMMANDS: &str = r#"
        rb.commands.register("wait", {
          description = "waits for the cancel",
          run = function(ctx)
            ctx.reply("started")
            while not ctx.cancelled() do rb.async.sleep(10) end
          end,
        })
        rb.commands.register("quiet", {
          description = "says one thing",
          run = function(ctx) ctx.reply("quiet done") end,
        })
        rb.commands.register("ask", {
          description = "starts a turn",
          run = function(ctx) ctx.submit("asked: " .. ctx.raw) end,
        })
    "#;

    async fn run(client: &mut Client, id: &str, name: &str, args: &str) {
        client
            .send(ClientRequest::RunCommand {
                session_id: id.to_string(),
                name: name.to_string(),
                args: args.to_string(),
                origin: rb_ipc::CommandOrigin::Client,
            })
            .await;
    }

    async fn reply_text(client: &mut Client) -> String {
        let (text, _) = client
            .until("CommandReply", PROMPT, |e| match e {
                ServerEvent::CommandReply { text, .. } => Some(text.clone()),
                _ => None,
            })
            .await;
        text
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_waiting_command_holds_the_slot_and_cancel_turn_stops_it() {
        let (provider, _) = FnProvider::new(|_, _| text("done"));
        let s = test_session(fake_config(), provider, "regular", COMMANDS).await;
        let mut client = Client::connect(&s.app);
        client.attach(&s.id).await;

        run(&mut client, &s.id, "wait", "").await;
        assert_eq!(reply_text(&mut client).await, "started");

        client
            .send(ClientRequest::SendMessage {
                session_id: s.id.clone(),
                content: "hello".into(),
                mentions: Vec::new(),
                images: Vec::new(),
            })
            .await;
        let (refused, _) = client
            .until("a refusal", PROMPT, |e| match e {
                ServerEvent::Error { message, .. } => Some(message.clone()),
                _ => None,
            })
            .await;
        assert_eq!(refused, rb_ipc::TURN_IN_PROGRESS);

        client
            .send(ClientRequest::CancelTurn {
                session_id: s.id.clone(),
            })
            .await;
        let (error, _) = client
            .until("the command's end", PROMPT, |e| match e {
                ServerEvent::Error { message, .. } => Some(message.clone()),
                _ => None,
            })
            .await;
        assert!(error.contains("cancelled"), "{error}");

        // The slot is free again.
        run(&mut client, &s.id, "quiet", "").await;
        assert_eq!(reply_text(&mut client).await, "quiet done");
        // What it said arrives while it runs: the slot is freed just after.
        let deadline = Instant::now() + PROMPT;
        while s.app.turn_running(&s.id) {
            assert!(
                Instant::now() < deadline,
                "a command that asks for no turn leaves no slot held"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_command_that_submits_runs_its_turn_in_its_slot() {
        let (provider, _) = FnProvider::new(|_, _| text("answered"));
        let s = test_session(fake_config(), provider, "regular", COMMANDS).await;
        let mut client = Client::connect(&s.app);
        client.attach(&s.id).await;

        run(&mut client, &s.id, "ask", "something").await;
        let (_, seen) = client
            .until("TurnReady", Duration::from_secs(10), |e| {
                matches!(e, ServerEvent::TurnReady { .. }).then_some(())
            })
            .await;
        let user_text = seen.iter().find_map(|e| match e {
            ServerEvent::MessageAdded { message } if message.role == rb_ipc::Role::User => {
                Some(rb_engine::hooks::prompt_text(&message.content))
            }
            _ => None,
        });
        assert_eq!(user_text.as_deref(), Some("asked: something"), "{seen:?}");
        assert!(!s.app.turn_running(&s.id));
    }

    /// Regression: the `TurnCancelled` of a cancelled command stayed in the
    /// stream's turn, so the next message's result said it was cancelled.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cancelled_command_does_not_cancel_the_turn_after_it() {
        let (provider, _) = FnProvider::new(|_, _| text("answered"));
        let s = test_session(fake_config(), provider, "regular", COMMANDS).await;
        let mut client = Client::connect(&s.app);
        client.attach(&s.id).await;
        run(&mut client, &s.id, "wait", "").await;
        assert_eq!(reply_text(&mut client).await, "started");
        client
            .send(ClientRequest::CancelTurn {
                session_id: s.id.clone(),
            })
            .await;
        client
            .until("the command's end", PROMPT, |e| {
                matches!(e, ServerEvent::Error { .. }).then_some(())
            })
            .await;

        // The slot frees just after the command's reply.
        let mut turn = None;
        let deadline = Instant::now() + PROMPT;
        while turn.is_none() {
            client
                .send(ClientRequest::SendMessage {
                    session_id: s.id.clone(),
                    content: "hello".into(),
                    mentions: Vec::new(),
                    images: Vec::new(),
                })
                .await;
            let (accepted, _) = client
                .until("the reply to the message", PROMPT, |e| match e {
                    ServerEvent::Error { message, .. } if message == rb_ipc::TURN_IN_PROGRESS => {
                        Some(false)
                    }
                    ServerEvent::MessageAdded { .. } => Some(true),
                    _ => None,
                })
                .await;
            if accepted {
                turn = Some(());
            }
            assert!(Instant::now() < deadline, "the slot never freed");
        }
        client
            .until("TurnReady", Duration::from_secs(10), |e| {
                matches!(e, ServerEvent::TurnReady { .. }).then_some(())
            })
            .await;

        let results: Vec<_> = client
            .stream()
            .into_iter()
            .filter_map(|e| match e.event {
                rb_ipc::stream::Event::Result(result) => Some(result),
                _ => None,
            })
            .collect();
        assert_eq!(results.len(), 1, "{results:?}");
        assert_eq!(
            results[0].subtype,
            rb_ipc::stream::ResultSubtype::Success,
            "{results:?}"
        );
        assert_eq!(results[0].result, "answered");
    }

    /// The reply is how the client that ran a command learns it is over:
    /// the stream says nothing when a command ends without a turn.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_reply_says_whether_the_command_started_a_turn() {
        let (provider, _) = FnProvider::new(|_, _| text("answered"));
        let s = test_session(fake_config(), provider, "regular", COMMANDS).await;
        let mut client = Client::connect(&s.app);
        client.attach(&s.id).await;

        let done = |turn: bool| {
            move |e: &ServerEvent| match e {
                ServerEvent::CommandDone { turn: seen, .. } if *seen == turn => Some(()),
                _ => None,
            }
        };
        run(&mut client, &s.id, "quiet", "").await;
        let (_, seen) = client.until("CommandDone", PROMPT, done(false)).await;
        assert!(
            seen.iter()
                .any(|e| matches!(e, ServerEvent::CommandReply { .. })),
            "what the command said comes before its end: {seen:?}"
        );

        run(&mut client, &s.id, "ask", "something").await;
        client.until("CommandDone", PROMPT, done(true)).await;
        client
            .until("TurnReady", Duration::from_secs(10), |e| {
                matches!(e, ServerEvent::TurnReady { .. }).then_some(())
            })
            .await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_client_that_does_not_own_the_session_cannot_run_a_command() {
        let (provider, _) = FnProvider::new(|_, _| text("done"));
        let s = test_session(fake_config(), provider, "regular", COMMANDS).await;
        let mut owner = Client::connect(&s.app);
        owner.attach(&s.id).await;
        let mut reader = Client::connect(&s.app);
        reader.attach(&s.id).await;

        run(&mut reader, &s.id, "quiet", "").await;
        let (error, _) = reader
            .until("a refusal", PROMPT, |e| match e {
                ServerEvent::Error { message, .. } => Some(message.clone()),
                _ => None,
            })
            .await;
        assert!(error.contains("read-only"), "{error}");
    }
}

/// The plugin channel over the socket: what a client attached later is sent,
/// and a request's reply carries its id back.
mod plugin_channel {
    use super::*;

    /// A user's `init.lua` that answers `set` by sending its payload.
    const LUA: &str = r#"
        rb.rpc.register("set", function(params, ctx)
          rb.emit("count", params.n)
          return { n = params.n, client = ctx.client }
        end)
        rb.rpc.register("fail", function() error("no such item") end)
    "#;

    fn request(s: &TestSession, id: u64, method: &str, params: serde_json::Value) -> ClientRequest {
        ClientRequest::PluginRequest {
            session_id: Some(s.id.clone()),
            plugin: "user".to_string(),
            method: method.to_string(),
            params,
            id,
            timeout_ms: None,
        }
    }

    fn reply_of(event: &ServerEvent, want: u64) -> Option<(serde_json::Value, Option<String>)> {
        match event {
            ServerEvent::PluginReply {
                id, result, error, ..
            } if *id == want => Some((result.clone(), error.clone())),
            _ => None,
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_request_is_answered_with_its_id_and_the_payload_reaches_the_stream() {
        let (provider, _) = FnProvider::new(|_, _| text("unused"));
        let s = test_session(fake_config(), provider, "regular", LUA).await;
        let mut owner = Client::connect(&s.app);
        owner.attach(&s.id).await;

        // One at a time: requests are answered as their handlers finish, so
        // the replies of two in flight come in either order.
        owner.send(request(&s, 7, "set", json!({ "n": 3 }))).await;
        let (ok, _) = owner
            .until("the reply to 7", PROMPT, |e| reply_of(e, 7))
            .await;
        assert_eq!(ok, (json!({ "n": 3, "client": "test" }), None));
        owner.send(request(&s, 8, "fail", json!(null))).await;
        let (failed, _) = owner
            .until("the reply to 8", PROMPT, |e| reply_of(e, 8))
            .await;
        let error = failed.1.expect("an error");
        assert!(error.contains("no such item"), "{error}");
        assert_eq!(failed.0, serde_json::Value::Null);

        // A payload is pushed to the client, and takes no place in the
        // session's stream.
        let streamed: Vec<_> = owner
            .raw
            .iter()
            .filter_map(|line| match serde_json::from_str(line) {
                Ok(ServerMessage::Push {
                    event:
                        ServerEvent::Plugin {
                            plugin,
                            name,
                            payload,
                            ..
                        },
                }) => Some((plugin, name, payload)),
                _ => None,
            })
            .collect();
        assert_eq!(
            streamed,
            [("user".to_string(), "count".to_string(), json!(3))]
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_client_that_attaches_later_is_sent_what_the_plugin_sent_before() {
        let (provider, _) = FnProvider::new(|_, _| text("unused"));
        let s = test_session(fake_config(), provider, "regular", LUA).await;
        let mut owner = Client::connect(&s.app);
        owner.attach(&s.id).await;
        owner.send(request(&s, 1, "set", json!({ "n": 5 }))).await;
        owner.until("the reply", PROMPT, |e| reply_of(e, 1)).await;

        let mut late = Client::connect(&s.app);
        late.send(ClientRequest::AttachSession {
            session_id: s.id.clone(),
        })
        .await;
        let (payload, _) = late
            .until("the payload", PROMPT, |e| match e {
                ServerEvent::Plugin {
                    plugin,
                    name,
                    payload,
                    ..
                } => Some((plugin.clone(), name.clone(), payload.clone())),
                _ => None,
            })
            .await;
        assert_eq!(payload, ("user".to_string(), "count".to_string(), json!(5)));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_read_only_client_may_not_ask_and_a_request_without_a_session_says_why() {
        let (provider, _) = FnProvider::new(|_, _| text("unused"));
        let s = test_session(fake_config(), provider, "regular", LUA).await;
        let mut owner = Client::connect(&s.app);
        owner.attach(&s.id).await;
        let mut observer = Client::connect(&s.app);
        observer.attach(&s.id).await;

        observer
            .send(request(&s, 4, "set", json!({ "n": 1 })))
            .await;
        let (refused, _) = observer
            .until("the reply to 4", PROMPT, |e| reply_of(e, 4))
            .await;
        assert!(refused.1.expect("an error").contains("read-only"));
        assert!(
            s.app.plugin_payload_events(&s.id).is_empty(),
            "the handler never ran"
        );

        owner
            .send(ClientRequest::PluginRequest {
                session_id: None,
                plugin: "user".to_string(),
                method: "set".to_string(),
                params: json!({}),
                id: 9,
                timeout_ms: None,
            })
            .await;
        let (daemon, _) = owner
            .until("the reply to 9", PROMPT, |e| reply_of(e, 9))
            .await;
        assert!(daemon.1.expect("an error").contains("needs a session"));
    }
}

/// A fake stream with observable activity before its measured response ends.
struct RunMetricsProvider {
    gate: Arc<tokio::sync::Notify>,
}

#[async_trait::async_trait]
impl Provider for RunMetricsProvider {
    async fn send(&self, _request: ProviderRequest) -> anyhow::Result<ProviderEventStream> {
        let (tx, rx) = mpsc::unbounded_channel();
        let gate = self.gate.clone();
        tokio::spawn(async move {
            let _ = tx.send(Ok(ProviderEvent::MessageStart));
            let _ = tx.send(Ok(ProviderEvent::TextDelta {
                text: "working".into(),
            }));
            gate.notified().await;
            let _ = tx.send(Ok(ProviderEvent::MessageStop {
                stop_reason: StopReason::EndTurn,
                usage: Some(rb_schema::usage::Usage {
                    input_tokens: 41,
                    output_tokens: 7,
                    ..Default::default()
                }),
            }));
        });
        Ok(Box::pin(rb_providers::ChannelStream::new(rx)))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_run_metrics_and_reconnect_snapshot_over_socket() {
    let gate = Arc::new(tokio::sync::Notify::new());
    let provider = Arc::new(RunMetricsProvider { gate: gate.clone() });
    let s = test_session(fake_config(), provider, "regular", "").await;
    register_test_agent(&s.app, &s.id, "worker").await;
    let mut client = Client::connect(&s.app);
    client.attach(&s.id).await;
    // A second client holds the session while the first one reconnects.
    let mut keeper = Client::connect(&s.app);
    keeper.attach(&s.id).await;
    let request = rb_agent::agents::SpawnRequest {
        write_refusals: Default::default(),
        parent_session_id: s.id.clone(),
        agent: "worker".into(),
        task: "wait".into(),
        cwd: s.work.clone(),
        title: None,
        mode_override: None,
        provider_override: None,
        model_override: None,
        effort: None,
        surface: rb_agent::agents::SpawnSurface::Inline,
        workspace_roots: Vec::new(),
        parent_tool_use_id: None,
        output_schema: None,
        isolation: None,
    };
    let app = s.app.clone();
    let child = tokio::spawn(async move { app.spawn_child(request).await });
    let (active, _) = client
        .until("live activity", PROMPT, |event| match event {
            ServerEvent::RunList { runs } => runs
                .iter()
                .find(|run| run.activity.as_deref() == Some("writing"))
                .cloned(),
            _ => None,
        })
        .await;
    assert!(active.started_at.is_some());
    assert!(active.elapsed_ms.is_some());
    assert!(active.usage.is_none());
    assert!(!child.is_finished());
    drop(client.writer);
    client.server.await.unwrap();
    let mut reconnected = Client::connect(&s.app);
    reconnected.attach(&s.id).await;
    let (snapshot, _) = reconnected
        .until("reconnect roster", PROMPT, |event| match event {
            ServerEvent::RunList { runs } => {
                runs.iter().find(|run| run.run_id == active.run_id).cloned()
            }
            _ => None,
        })
        .await;
    assert_eq!(snapshot.activity, active.activity);
    assert_eq!(snapshot.started_at, active.started_at);
    assert!(snapshot.elapsed_ms >= active.elapsed_ms);
    gate.notify_one();
    tokio::time::timeout(PROMPT, child)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let (finished, events) = reconnected
        .until("finished metrics", PROMPT, |event| match event {
            ServerEvent::RunList { runs } => runs
                .iter()
                .find(|run| {
                    run.run_id == active.run_id && run.status == rb_ipc::AgentRunStatus::Succeeded
                })
                .cloned(),
            _ => None,
        })
        .await;
    assert!(events.iter().any(|event| matches!(event, ServerEvent::RunList { runs }
        if runs.iter().any(|run| run.usage.as_ref().is_some_and(|usage| usage.output_tokens == 7)))));
    assert_eq!(finished.usage.as_ref().unwrap().input_tokens, 41);
    assert_eq!(finished.started_at, active.started_at);
    assert!(finished.activity.is_none());
    reconnected
        .send(ClientRequest::ListRuns {
            session_id: s.id.clone(),
        })
        .await;
    let (again, _) = reconnected
        .until("final snapshot", PROMPT, |event| match event {
            ServerEvent::RunList { runs } => {
                runs.iter().find(|run| run.run_id == active.run_id).cloned()
            }
            _ => None,
        })
        .await;
    assert_eq!(again.elapsed_ms, finished.elapsed_ms);
    assert_eq!(again.usage, finished.usage);
    drop(reconnected.writer);
    reconnected.server.await.unwrap();
}

/// Real protocol-2 sockets: a parent owner controls only its live descendants.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn owned_live_child_mode_control_over_socket() {
    let gate = Arc::new(tokio::sync::Notify::new());
    let s = team_session(&gate).await;
    let mut owner = Client::connect(&s.app);
    owner.attach(&s.id).await;
    let mut stranger = Client::connect(&s.app);
    stranger.attach(&s.id).await;
    let app = s.app.clone();
    let request = rb_agent::agents::SpawnRequest {
        write_refusals: Default::default(),
        parent_session_id: s.id.clone(),
        agent: "worker".into(),
        task: "wait".into(),
        cwd: s.work.clone(),
        title: None,
        mode_override: None,
        provider_override: None,
        model_override: None,
        effort: None,
        surface: rb_agent::agents::SpawnSurface::Inline,
        workspace_roots: Vec::new(),
        parent_tool_use_id: None,
        output_schema: None,
        isolation: None,
    };
    let child = tokio::spawn(async move { app.spawn_child(request).await });
    let (child_id, _) = owner
        .until("child", PROMPT, |e| match e {
            ServerEvent::ChildSpawned {
                child_session_id, ..
            } => Some(child_session_id.clone()),
            _ => None,
        })
        .await;
    let record = s.app.get_session(&s.id).await.unwrap().lock().await.clone();
    let events = s
        .app
        .open_session(
            None,
            record.provider_name,
            record.model_name,
            s.work.to_string_lossy().into_owned(),
        )
        .await
        .unwrap();
    let other_id = events
        .iter()
        .find_map(|e| match e {
            ServerEvent::SessionOpened { session_id, .. } => Some(session_id.clone()),
            _ => None,
        })
        .unwrap();
    stranger.attach(&other_id).await;
    // A forged record parent is not daemon-created live ancestry.
    s.app
        .get_session(&other_id)
        .await
        .unwrap()
        .lock()
        .await
        .parent_id = Some(s.id.clone());
    owner
        .send(ClientRequest::SetPermissionMode {
            session_id: other_id,
            mode: "dangerous".into(),
        })
        .await;
    owner
        .until("forged lineage denied", PROMPT, |e| {
            matches!(e, ServerEvent::Error { .. }).then_some(())
        })
        .await;
    owner
        .send(ClientRequest::ListPermissionModes {
            session_id: "arbitrary-session".into(),
            picker_id: None,
        })
        .await;
    owner
        .until("arbitrary session denied", PROMPT, |e| {
            matches!(e, ServerEvent::Error { .. }).then_some(())
        })
        .await;
    tokio::time::timeout(PROMPT, async {
        while s.app.get_runtime(&child_id).await.is_none() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    for target in [&child_id, "arbitrary-session"] {
        for request in [
            ClientRequest::ListPermissionModes {
                session_id: target.into(),
                picker_id: Some(41),
            },
            ClientRequest::SetPermissionMode {
                session_id: target.into(),
                mode: "dangerous".into(),
            },
        ] {
            stranger.send(request).await;
            stranger
                .until("denied", PROMPT, |e| {
                    matches!(e, ServerEvent::Error { .. }).then_some(())
                })
                .await;
        }
    }
    owner
        .send(ClientRequest::ListPermissionModes {
            session_id: child_id.clone(),
            picker_id: Some(42),
        })
        .await;
    owner
        .until("child modes", PROMPT, |e| match e {
            ServerEvent::PermissionModeList {
                picker_id: Some(42),
                ..
            } => Some(()),
            _ => None,
        })
        .await;
    owner
        .send(ClientRequest::SetPermissionMode {
            session_id: child_id.clone(),
            mode: "plan".into(),
        })
        .await;
    let ack_id = owner.next_id;
    owner
        .until("child mode ack", PROMPT, |e| match e {
            ServerEvent::PermissionModeChanged {
                session_id: Some(id),
                mode,
                ..
            } if id == &child_id && mode == "plan" => Some(()),
            _ => None,
        })
        .await;
    assert!(
        owner.raw.iter().any(|line| {
            let message: serde_json::Value = serde_json::from_str(line).unwrap();
            message["id"] == ack_id && line.contains("PermissionModeChanged")
        }),
        "parent socket must receive correlated mode ack: {:?}",
        owner.raw
    );
    assert_eq!(
        s.app
            .get_runtime(&child_id)
            .await
            .unwrap()
            .current_mode()
            .await,
        "plan"
    );
    assert_eq!(
        s.app.get_runtime(&s.id).await.unwrap().current_mode().await,
        "regular"
    );
    assert!(
        !child.is_finished(),
        "mode control must not wait for turn completion"
    );
    gate.notify_one();
    tokio::time::timeout(PROMPT, child)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    owner
        .send(ClientRequest::SetPermissionMode {
            session_id: child_id,
            mode: "dangerous".into(),
        })
        .await;
    owner
        .until("stale child denied", PROMPT, |e| {
            matches!(e, ServerEvent::Error { .. }).then_some(())
        })
        .await;
    drop(owner.writer);
    drop(stranger.writer);
    owner.server.await.unwrap();
    stranger.server.await.unwrap();
}

#[tokio::test]
async fn child_steer_spawn_holds_admission_until_its_mutation_finishes() {
    let (provider, _) = FnProvider::new(|_, _| text("unused"));
    let s = test_session(fake_config(), provider, "dangerous", "").await;
    let mut owner = Client::connect(&s.app);
    owner.attach(&s.id).await;
    owner
        .send(ClientRequest::ChildSteer {
            parent_id: s.id.clone(),
            child_id: "missing-child".into(),
            action_id: CHILD_STEER_ADMISSION_TEST_ID.into(),
            message: "held".into(),
        })
        .await;
    let (entered, release) = child_steer_admission_test_gate_handle();
    tokio::time::timeout(PROMPT, entered.notified())
        .await
        .expect("child steer task reached deterministic gate");

    let generation = s.app.begin_handoff().unwrap();
    let error = s
        .app
        .drain_handoff(generation, Duration::from_millis(20))
        .await
        .expect_err("in-flight child steer must keep drain pending");
    assert!(error.to_string().contains("timed out"));

    release.notify_one();
    owner
        .until("child steer completion", PROMPT, |event| {
            matches!(event, ServerEvent::Error { .. }).then_some(())
        })
        .await;
    owner.assert_loop_reads().await;
    drop(owner.writer);
    owner.server.await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn child_observation_relay_overflow_ends_only_the_watch() {
    let gate = Arc::new(tokio::sync::Notify::new());
    let s = team_session(&gate).await;
    let mut owner = Client::connect(&s.app);
    owner.attach(&s.id).await;
    let app = s.app.clone();
    let parent_id = s.id.clone();
    let child_cwd = s.work.clone();
    let child = tokio::spawn(async move {
        app.spawn_child(rb_agent::agents::SpawnRequest {
            write_refusals: Default::default(),
            parent_session_id: parent_id,
            agent: "worker".into(),
            task: "wait".into(),
            cwd: child_cwd,
            title: None,
            mode_override: None,
            provider_override: None,
            model_override: None,
            effort: None,
            surface: rb_agent::agents::SpawnSurface::Inline,
            workspace_roots: Vec::new(),
            parent_tool_use_id: None,
            output_schema: None,
            isolation: None,
        })
        .await
    });
    let (child_id, _) = owner
        .until("child", PROMPT, |event| match event {
            ServerEvent::ChildSpawned {
                child_session_id, ..
            } => Some(child_session_id.clone()),
            _ => None,
        })
        .await;
    tokio::time::timeout(PROMPT, async {
        while s.app.get_runtime(&child_id).await.is_none() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let child_bus = s.app.get_bus(&child_id).await.unwrap();
    owner
        .send(ClientRequest::WatchChild {
            observer_id: CHILD_OBSERVATION_RELAY_TEST_ID.into(),
            parent_session_id: s.id.clone(),
            child_session_id: child_id.clone(),
        })
        .await;
    let (entered, release) = child_observation_relay_test_gate();
    tokio::time::timeout(PROMPT, entered.notified())
        .await
        .expect("observation relay reached deterministic gate");

    // The relay holds so many messages. The bytes it holds have a bound too,
    // which `relay_overflow_is_bounded_by_serialized_bytes` covers: the
    // response to either is this one.
    for _ in 0..crate::attach::CHILD_OBSERVATION_RELAY_LIMIT {
        child_bus.send(ServerEvent::AssistantMessageStart);
        child_bus.send(ServerEvent::AssistantTextDelta { text: "x".into() });
    }
    assert_eq!(child_bus.observer_count(), 0, "overflow prunes observer");
    release.notify_one();
    owner
        .until("overflow ended observation", PROMPT, |event| {
            matches!(event, ServerEvent::ChildObservation { ended: true, .. }).then_some(())
        })
        .await;
    owner.assert_loop_reads().await;
    let parent_bus = s.app.get_bus(&s.id).await.unwrap();
    assert!(parent_bus.input_owner().is_some());
    assert!(s.app.get_session(&s.id).await.is_some());
    assert!(!child.is_finished());

    gate.notify_one();
    tokio::time::timeout(PROMPT, child)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    drop(owner.writer);
    owner.server.await.unwrap();
}

/// Observation uses a separate protocol stream, not attach/subscribe/resume.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn child_observation_socket_authorization_handoff_completion_and_cleanup() {
    let gate = Arc::new(tokio::sync::Notify::new());
    let s = team_session(&gate).await;
    let mut owner = Client::connect(&s.app);
    owner.attach(&s.id).await;
    // A headless reader: it holds the session, and the input of the owner,
    // when it leaves, goes to an interactive client, not to this one.
    let mut reader = Client::connect_as(&s.app, rb_ipc::ClientKind::Headless);
    reader.attach(&s.id).await;
    let mut unrelated = Client::connect(&s.app);
    let app = s.app.clone();
    let request = rb_agent::agents::SpawnRequest {
        write_refusals: Default::default(),
        parent_session_id: s.id.clone(),
        agent: "worker".into(),
        task: "wait".into(),
        cwd: s.work.clone(),
        title: None,
        mode_override: None,
        provider_override: None,
        model_override: None,
        effort: None,
        surface: rb_agent::agents::SpawnSurface::Inline,
        workspace_roots: Vec::new(),
        parent_tool_use_id: None,
        output_schema: None,
        isolation: None,
    };
    let child = tokio::spawn(async move { app.spawn_child(request).await });
    let (child_id, _) = owner
        .until("child", PROMPT, |event| match event {
            ServerEvent::ChildSpawned {
                child_session_id, ..
            } => Some(child_session_id.clone()),
            _ => None,
        })
        .await;
    tokio::time::timeout(PROMPT, async {
        while s.app.get_runtime(&child_id).await.is_none() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let parent_bus = s.app.get_bus(&s.id).await.unwrap();
    let bus = s.app.get_bus(&child_id).await.unwrap();
    let parent_writers = parent_bus.writer_count();
    let record = s.app.get_session(&s.id).await.unwrap().lock().await.clone();
    let opened = s
        .app
        .open_session(
            None,
            record.provider_name,
            record.model_name,
            s.work.to_string_lossy().into_owned(),
        )
        .await
        .unwrap();
    let other = opened
        .iter()
        .find_map(|event| match event {
            ServerEvent::SessionOpened { session_id, .. } => Some(session_id.clone()),
            _ => None,
        })
        .unwrap();
    unrelated.attach(&other).await;
    s.app
        .get_session(&other)
        .await
        .unwrap()
        .lock()
        .await
        .parent_id = Some(s.id.clone());
    for (client, parent, target) in [
        (&mut unrelated, other.clone(), child_id.clone()),
        (&mut owner, s.id.clone(), other.clone()),
    ] {
        client
            .send(ClientRequest::WatchChild {
                observer_id: "forged".into(),
                parent_session_id: parent,
                child_session_id: target,
            })
            .await;
        client
            .until(
                "unrelated live owner or forged lineage refused",
                PROMPT,
                |event| matches!(event, ServerEvent::ChildObservationRejected { .. }).then_some(()),
            )
            .await;
    }
    // A restart must not hide the work it is waiting for or relax
    // observation authority. Watch, switch and unwatch during the drain.
    let generation = s.app.begin_swap().unwrap();
    for client in [&mut reader, &mut unrelated] {
        client
            .send(ClientRequest::WatchChild {
                observer_id: "denied".into(),
                parent_session_id: s.id.clone(),
                child_session_id: child_id.clone(),
            })
            .await;
        client
            .until("denied watch", PROMPT, |e| {
                matches!(e, ServerEvent::ChildObservationRejected { .. }).then_some(())
            })
            .await;
    }
    assert_eq!(bus.observer_count(), 0);
    assert!(!bus.has_input_owner());
    for n in 0..12 {
        let id = format!("watch-{n}");
        owner
            .send(ClientRequest::WatchChild {
                observer_id: id.clone(),
                parent_session_id: s.id.clone(),
                child_session_id: child_id.clone(),
            })
            .await;
        owner
            .until("snapshot", PROMPT, |e| match e {
                ServerEvent::ChildObservation {
                    observer_id,
                    parent_session_id,
                    child_session_id: c,
                    snapshot: true,
                    events,
                    ..
                } if observer_id == &id => {
                    assert_eq!(parent_session_id, &s.id);
                    assert_eq!(c, &child_id);
                    assert!(
                        events
                            .iter()
                            .any(|e| matches!(e, ServerEvent::MessageAdded { .. }))
                    );
                    Some(())
                }
                _ => None,
            })
            .await;
        assert!(
            !child.is_finished(),
            "watch must not wait for the child's turn lock"
        );
        assert!(!bus.has_input_owner());
        assert_eq!(bus.writer_count(), 0);
        assert_eq!(bus.observer_count(), 1);
        assert_eq!(parent_bus.writer_count(), parent_writers);
        // Unscoped approval events are deliberately not part of the observer channel.
        bus.send(ServerEvent::AssistantTextDelta {
            text: format!("delta-{n}"),
        });
        owner.until("live delta", PROMPT, |e| match e {
            ServerEvent::ChildObservation { observer_id, snapshot: false, events, .. } if observer_id == &id =>
                events.iter().any(|e| matches!(e, ServerEvent::AssistantTextDelta { text } if text == &format!("delta-{n}"))).then_some(()),
            _ => None,
        }).await;
        owner
            .send(ClientRequest::UnwatchChild { observer_id: id })
            .await;
        owner.assert_loop_reads().await;
        assert_eq!(bus.observer_count(), 0);
    }
    s.app.reopen_handoff(generation).unwrap();
    owner
        .send(ClientRequest::WatchChild {
            observer_id: "revoked".into(),
            parent_session_id: s.id.clone(),
            child_session_id: child_id.clone(),
        })
        .await;
    owner
        .until("revocation snapshot", PROMPT, |e| {
            matches!(e, ServerEvent::ChildObservation { snapshot: true, .. }).then_some(())
        })
        .await;
    let owner_id = parent_bus.input_owner().expect("the owner");
    parent_bus.detach(owner_id); // revoke independently of connection bookkeeping
    owner
        .until("revoked watch ended while child runs", PROMPT, |event| {
            matches!(event, ServerEvent::ChildObservation { ended: true, .. }).then_some(())
        })
        .await;
    assert_eq!(bus.observer_count(), 0);
    assert!(!child.is_finished());
    owner
        .send(ClientRequest::DetachSession {
            session_id: s.id.clone(),
        })
        .await;
    owner
        .until("detached", PROMPT, |e| {
            matches!(e, ServerEvent::DetachAcknowledged { .. }).then_some(())
        })
        .await;
    assert_eq!(bus.observer_count(), 0);
    owner.attach(&s.id).await;
    owner
        .send(ClientRequest::WatchChild {
            observer_id: "disconnect".into(),
            parent_session_id: s.id.clone(),
            child_session_id: child_id.clone(),
        })
        .await;
    owner
        .until("disconnect snapshot", PROMPT, |e| {
            matches!(e, ServerEvent::ChildObservation { snapshot: true, .. }).then_some(())
        })
        .await;
    drop(owner.writer);
    tokio::time::timeout(PROMPT, owner.server)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(bus.observer_count(), 0);
    let mut owner = Client::connect(&s.app);
    owner.attach(&s.id).await;
    owner
        .send(ClientRequest::WatchChild {
            observer_id: "final".into(),
            parent_session_id: s.id.clone(),
            child_session_id: child_id.clone(),
        })
        .await;
    owner
        .until("final snapshot", PROMPT, |e| {
            matches!(e, ServerEvent::ChildObservation { snapshot: true, .. }).then_some(())
        })
        .await;
    gate.notify_one();
    tokio::time::timeout(PROMPT, child)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let (_, before) = owner
        .until("ended", PROMPT, |e| {
            matches!(e, ServerEvent::ChildObservation { ended: true, .. }).then_some(())
        })
        .await;
    assert!(before.iter().any(
        |event| matches!(event, ServerEvent::ChildObservation { events, .. }
        if events.iter().any(|e| matches!(e, ServerEvent::AssistantMessageFinished { .. })))
    ));
    assert_eq!(bus.observer_count(), 0);
    assert!(!bus.has_input_owner());
    // A completed child is viewed from its saved transcript: the view opens
    // and ends at once, and registers nothing on any bus.
    owner
        .send(ClientRequest::WatchChild {
            observer_id: "stale".into(),
            parent_session_id: s.id.clone(),
            child_session_id: child_id,
        })
        .await;
    owner
        .until("completed child's saved view", PROMPT, |e| {
            matches!(
                e,
                ServerEvent::ChildObservation {
                    snapshot: true,
                    ended: true,
                    ..
                }
            )
            .then_some(())
        })
        .await;
    drop(owner.writer);
    drop(reader.writer);
    drop(unrelated.writer);
    owner.server.await.unwrap();
    reader.server.await.unwrap();
    unrelated.server.await.unwrap();
}

/// A provider request is a deterministic barrier, not a scheduling delay.
struct ChildBoundaryProvider {
    requests: mpsc::UnboundedSender<ProviderRequest>,
    release: Arc<tokio::sync::Notify>,
}

#[async_trait::async_trait]
impl Provider for ChildBoundaryProvider {
    async fn send(&self, request: ProviderRequest) -> anyhow::Result<ProviderEventStream> {
        self.requests.send(request).unwrap();
        self.release.notified().await;
        let (tx, rx) = mpsc::unbounded_channel();
        for event in [
            ProviderEvent::MessageStart,
            ProviderEvent::TextDelta {
                text: "boundary answer".into(),
            },
            ProviderEvent::MessageStop {
                stop_reason: StopReason::EndTurn,
                usage: None,
            },
        ] {
            tx.send(Ok(event)).unwrap();
        }
        Ok(Box::pin(rb_providers::ChannelStream::new(rx)))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn child_steering_socket_next_request_without_owner_switch_or_parent_turn() {
    use rb_ipc::ChildSteerStatus as Status;
    let (tx, mut requests) = mpsc::unbounded_channel();
    let release = Arc::new(tokio::sync::Notify::new());
    let s = test_session(
        fake_config(),
        Arc::new(ChildBoundaryProvider {
            requests: tx,
            release: release.clone(),
        }),
        "dangerous",
        "",
    )
    .await;
    register_test_agent(&s.app, &s.id, "worker").await;
    let mut owner = Client::connect(&s.app);
    owner.attach(&s.id).await;
    let mut observer = Client::connect(&s.app);
    observer.attach(&s.id).await;
    let parent_runtime = s.app.get_runtime(&s.id).await.unwrap();
    let app = s.app.clone();
    let request = rb_agent::agents::SpawnRequest {
        write_refusals: Default::default(),
        parent_session_id: s.id.clone(),
        agent: "worker".into(),
        task: "work".into(),
        cwd: s.work.clone(),
        title: None,
        mode_override: None,
        provider_override: None,
        model_override: None,
        effort: None,
        surface: rb_agent::agents::SpawnSurface::Inline,
        workspace_roots: Vec::new(),
        parent_tool_use_id: None,
        output_schema: None,
        isolation: None,
    };
    let child = tokio::spawn(async move { app.spawn_child(request).await });
    let first = tokio::time::timeout(PROMPT, requests.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(!format!("{first:?}").contains("steering text"));
    let (child_id, _) = owner
        .until("child", PROMPT, |e| match e {
            ServerEvent::ChildSpawned {
                child_session_id, ..
            } => Some(child_session_id.clone()),
            _ => None,
        })
        .await;
    let child_runtime = s.app.get_runtime(&child_id).await.unwrap();
    let steer = || ClientRequest::ChildSteer {
        parent_id: s.id.clone(),
        child_id: child_id.clone(),
        action_id: "one".into(),
        message: "steering text".into(),
    };
    observer.send(steer()).await;
    observer
        .until("observer denied", PROMPT, |e| {
            matches!(e, ServerEvent::Error { .. }).then_some(())
        })
        .await;
    owner.send(steer()).await;
    owner.until("accepted not delivered", PROMPT, |e| matches!(e,
        ServerEvent::ChildSteerReceipt { status: Status::Accepted, action_id, .. } if action_id == "one").then_some(())).await;
    owner.send(steer()).await;
    owner
        .until("idempotent pending", PROMPT, |e| {
            matches!(
                e,
                ServerEvent::ChildSteerReceipt {
                    status: Status::Pending,
                    ..
                }
            )
            .then_some(())
        })
        .await;
    release.notify_one();
    let second = tokio::time::timeout(PROMPT, requests.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(second.messages.iter().flat_map(|m| &m.content).filter(|b|
        matches!(b, rb_schema::transcript::ContentBlock::Text { text } if text == "steering text")).count(), 1);
    owner
        .until("durable delivered receipt", PROMPT, |e| {
            matches!(
                e,
                ServerEvent::ChildSteerReceipt {
                    status: Status::Delivered,
                    ..
                }
            )
            .then_some(())
        })
        .await;
    assert!(Arc::ptr_eq(
        &child_runtime,
        &s.app.get_runtime(&child_id).await.unwrap()
    ));
    assert!(Arc::ptr_eq(
        &parent_runtime,
        &s.app.get_runtime(&s.id).await.unwrap()
    ));
    assert!(!s.app.turn_running(&s.id));
    assert!(!s.app.get_bus(&child_id).await.unwrap().has_input_owner());
    release.notify_one();
    tokio::time::timeout(PROMPT, child)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let record = s.app.store().load(&child_id).await.unwrap();
    assert!(
        record.owner_inputs.is_empty(),
        "ancestral owner text is not child Auto authority"
    );
    assert!(
        s.app
            .get_session(&s.id)
            .await
            .unwrap()
            .lock()
            .await
            .owner_inputs
            .is_empty()
    );
    assert!(
        requests.try_recv().is_err(),
        "no replacement child or parent request"
    );
    owner
        .send(ClientRequest::ChildSteer {
            parent_id: s.id.clone(),
            child_id,
            action_id: "late".into(),
            message: "never wake".into(),
        })
        .await;
    owner
        .until("completed child denied", PROMPT, |e| {
            matches!(e, ServerEvent::Error { .. }).then_some(())
        })
        .await;
    drop(owner.writer);
    drop(observer.writer);
    owner.server.await.unwrap();
    observer.server.await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn child_steering_does_not_settle_approval_and_follows_tool_result() {
    use rb_ipc::ChildSteerStatus as Status;
    let (provider, requests) = FnProvider::new(|n, _| match n {
        0 => tool_calls(&[("child-shell", "shell", json!({"command":"echo boundary"}))]),
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "regular", "").await;
    rb_engine_testing::register_test_agent_with_tools(
        &s.app,
        &s.id,
        "worker",
        rb_agent::agents::ToolCapability::All,
    )
    .await;
    let mut owner = Client::connect(&s.app);
    owner.attach(&s.id).await;
    let app = s.app.clone();
    let request = rb_agent::agents::SpawnRequest {
        write_refusals: Default::default(),
        parent_session_id: s.id.clone(),
        agent: "worker".into(),
        task: "work".into(),
        cwd: s.work.clone(),
        title: None,
        mode_override: None,
        provider_override: None,
        model_override: None,
        effort: None,
        surface: rb_agent::agents::SpawnSurface::Inline,
        workspace_roots: Vec::new(),
        parent_tool_use_id: None,
        output_schema: None,
        isolation: None,
    };
    let child = tokio::spawn(async move { app.spawn_child(request).await });
    let (child_id, _) = owner
        .until("child", PROMPT, |e| match e {
            ServerEvent::ChildSpawned {
                child_session_id, ..
            } => Some(child_session_id.clone()),
            _ => None,
        })
        .await;
    let (items, _) = owner
        .until("approval wait", PROMPT, |e| match e {
            ServerEvent::BatchApprovalRequested { items, .. } => Some(items.clone()),
            _ => None,
        })
        .await;
    owner
        .send(ClientRequest::ChildSteer {
            parent_id: s.id.clone(),
            child_id: child_id.clone(),
            action_id: "approval-steer".into(),
            message: "after tools".into(),
        })
        .await;
    owner
        .until("accepted during approval", PROMPT, |e| {
            matches!(
                e,
                ServerEvent::ChildSteerReceipt {
                    status: Status::Accepted,
                    ..
                }
            )
            .then_some(())
        })
        .await;
    // A round trip proves the daemon is responsive while the approval remains.
    owner.assert_loop_reads().await;
    assert_eq!(requests.lock().unwrap().len(), 1);
    assert!(!child.is_finished());
    owner
        .send(ClientRequest::BatchApprovalResponse {
            session_id: s.id.clone(),
            decisions: items
                .iter()
                .map(|item| (item.approval_id.clone(), ApprovalDecision::approve_once()))
                .collect(),
        })
        .await;
    tokio::time::timeout(PROMPT, child)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let requests = requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 2);
    let messages = &requests[1].messages;
    let result = messages.iter().position(|m| m.content.iter().any(|b|
        matches!(b, rb_schema::transcript::ContentBlock::ToolResult { tool_use_id, .. } if tool_use_id == "child-shell"))).unwrap();
    let steer = messages
        .iter()
        .position(|m| {
            m.content.iter().any(|b|
        matches!(b, rb_schema::transcript::ContentBlock::Text { text } if text == "after tools"))
        })
        .unwrap();
    assert!(result < steer);
    drop(requests);
    assert!(
        s.app
            .store()
            .load(&child_id)
            .await
            .unwrap()
            .owner_inputs
            .is_empty()
    );
    drop(owner.writer);
    owner.server.await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn child_steering_parent_keeps_running_and_tool_batch_finishes_first() {
    use rb_schema::transcript::{ContentBlock, Role};
    let work = rb_engine_testing::scratch_dir();
    let parent_started = work.join("parent-started");
    let parent_gate = work.join("parent-gate");
    let child_started = work.join("child-started");
    let child_gate = work.join("child-gate");
    let command = |started: &std::path::Path, gate: &std::path::Path| {
        format!(
            "touch {}; until [ -e {} ]; do sleep 0.02; done; echo done",
            started.display(),
            gate.display()
        )
    };
    let parent_command = command(&parent_started, &parent_gate);
    let child_command = command(&child_started, &child_gate);
    let (provider, requests) = FnProvider::new(move |_, request| {
        let parent = request
            .messages
            .iter()
            .flat_map(|m| &m.content)
            .any(|b| matches!(b, ContentBlock::Text { text } if text == "parent lead"));
        if request.messages.iter().any(|m| m.role == Role::Tool) {
            return text("done");
        }
        if parent {
            tool_calls(&[("parent-call", "shell", json!({"command":parent_command}))])
        } else {
            tool_calls(&[("child-call", "shell", json!({"command":child_command}))])
        }
    });
    let s = test_session(fake_config(), provider, "dangerous", "").await;
    rb_engine_testing::register_test_agent_with_tools(
        &s.app,
        &s.id,
        "worker",
        rb_agent::agents::ToolCapability::All,
    )
    .await;
    let mut owner = Client::connect(&s.app);
    owner.attach(&s.id).await;
    owner
        .send(ClientRequest::SendMessage {
            session_id: s.id.clone(),
            content: "parent lead".into(),
            mentions: Vec::new(),
            images: Vec::new(),
        })
        .await;
    wait_for_file(&parent_started).await;
    let parent_runtime = s.app.get_runtime(&s.id).await.unwrap();
    let app = s.app.clone();
    let request = rb_agent::agents::SpawnRequest {
        write_refusals: Default::default(),
        parent_session_id: s.id.clone(),
        agent: "worker".into(),
        task: "child task".into(),
        cwd: s.work.clone(),
        title: None,
        mode_override: None,
        provider_override: None,
        model_override: None,
        effort: None,
        surface: rb_agent::agents::SpawnSurface::Inline,
        workspace_roots: Vec::new(),
        parent_tool_use_id: None,
        output_schema: None,
        isolation: None,
    };
    let child = tokio::spawn(async move { app.spawn_child(request).await });
    let (child_id, _) = owner
        .until("child", PROMPT, |e| match e {
            ServerEvent::ChildSpawned {
                child_session_id, ..
            } => Some(child_session_id.clone()),
            _ => None,
        })
        .await;
    wait_for_file(&child_started).await;
    owner
        .send(ClientRequest::ChildSteer {
            parent_id: s.id.clone(),
            child_id: child_id.clone(),
            action_id: "during-tools".into(),
            message: "child guidance".into(),
        })
        .await;
    owner
        .until("accepted", PROMPT, |e| {
            matches!(
                e,
                ServerEvent::ChildSteerReceipt {
                    status: rb_ipc::ChildSteerStatus::Accepted,
                    ..
                }
            )
            .then_some(())
        })
        .await;
    assert_eq!(requests.lock().unwrap().len(), 2);
    std::fs::write(&child_gate, "").unwrap();
    tokio::time::timeout(PROMPT, child)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(s.app.turn_running(&s.id), "the parent never stopped");
    assert!(Arc::ptr_eq(
        &parent_runtime,
        &s.app.get_runtime(&s.id).await.unwrap()
    ));
    let record = s.app.store().load(&child_id).await.unwrap();
    let tool = record
        .messages
        .iter()
        .position(|m| m.role == Role::Tool)
        .unwrap();
    let steer = record
        .messages
        .iter()
        .position(|m| {
            m.content
                .iter()
                .any(|b| matches!(b, ContentBlock::Text { text } if text == "child guidance"))
        })
        .unwrap();
    assert!(tool < steer);
    std::fs::write(&parent_gate, "").unwrap();
    owner
        .until("parent continued", PROMPT, |e| {
            matches!(e, ServerEvent::TurnReady { .. }).then_some(())
        })
        .await;
    assert_eq!(
        requests.lock().unwrap().len(),
        4,
        "two original turns, no replacements"
    );
    let parent = s.app.get_session(&s.id).await.unwrap().lock().await.clone();
    assert_eq!(parent.owner_inputs.len(), 1);
    assert_eq!(parent.owner_inputs[0].text, "parent lead");
    assert!(record.owner_inputs.is_empty());
    drop(owner.writer);
    owner.server.await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn child_steering_socket_owner_transfer_revokes_pending_without_promotion() {
    child_steering_watcher_owner_transfer(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn child_observation_watcher_cannot_steer_after_parent_authority_revoked() {
    child_steering_watcher_owner_transfer(true).await;
}

async fn child_steering_watcher_owner_transfer(revoke_while_connected: bool) {
    use rb_ipc::ChildSteerStatus as Status;
    let (tx, mut requests) = mpsc::unbounded_channel();
    let release = Arc::new(tokio::sync::Notify::new());
    let s = test_session(
        fake_config(),
        Arc::new(ChildBoundaryProvider {
            requests: tx,
            release: release.clone(),
        }),
        "dangerous",
        "",
    )
    .await;
    register_test_agent(&s.app, &s.id, "worker").await;
    let mut owner = Client::connect(&s.app);
    owner.attach(&s.id).await;
    let mut observer = Client::connect(&s.app);
    observer.attach(&s.id).await;
    let app = s.app.clone();
    let request = rb_agent::agents::SpawnRequest {
        write_refusals: Default::default(),
        parent_session_id: s.id.clone(),
        agent: "worker".into(),
        task: "work".into(),
        cwd: s.work.clone(),
        title: None,
        mode_override: None,
        provider_override: None,
        model_override: None,
        effort: None,
        surface: rb_agent::agents::SpawnSurface::Inline,
        workspace_roots: Vec::new(),
        parent_tool_use_id: None,
        output_schema: None,
        isolation: None,
    };
    let child = tokio::spawn(async move { app.spawn_child(request).await });
    tokio::time::timeout(PROMPT, requests.recv())
        .await
        .unwrap()
        .unwrap();
    let (child_id, _) = owner
        .until("child", PROMPT, |e| match e {
            ServerEvent::ChildSpawned {
                child_session_id, ..
            } => Some(child_session_id.clone()),
            _ => None,
        })
        .await;
    let steer = |action: &str| ClientRequest::ChildSteer {
        parent_id: s.id.clone(),
        child_id: child_id.clone(),
        action_id: action.into(),
        message: "revoked steering text".into(),
    };
    owner
        .send(ClientRequest::WatchChild {
            observer_id: "steering-watch".into(),
            parent_session_id: s.id.clone(),
            child_session_id: child_id.clone(),
        })
        .await;
    owner
        .until("watch snapshot", PROMPT, |e| {
            matches!(e, ServerEvent::ChildObservation { snapshot: true, .. }).then_some(())
        })
        .await;
    let child_bus = s.app.get_bus(&child_id).await.unwrap();
    assert_eq!(child_bus.observer_count(), 1);
    assert!(!child_bus.has_input_owner());
    assert_eq!(child_bus.writer_count(), 0);
    owner.send(steer("revoked")).await;
    owner
        .until("accepted", PROMPT, |e| {
            matches!(
                e,
                ServerEvent::ChildSteerReceipt {
                    status: Status::Accepted,
                    ..
                }
            )
            .then_some(())
        })
        .await;
    if revoke_while_connected {
        // A still-connected watcher loses control as soon as its retained parent
        // ownership is revoked; the watch is not an independent authority grant.
        let parent_bus = s.app.get_bus(&s.id).await.unwrap();
        let owner_id = parent_bus.input_owner().expect("the owner");
        parent_bus.detach(owner_id);
        owner
            .until("watch revoked", PROMPT, |e| {
                matches!(e, ServerEvent::ChildObservation { ended: true, .. }).then_some(())
            })
            .await;
        assert_eq!(child_bus.observer_count(), 0);
        owner.send(steer("former-watcher")).await;
        owner
            .until("watch did not retain parent authority", PROMPT, |e| {
                matches!(e, ServerEvent::Error { .. }).then_some(())
            })
            .await;
        assert!(!child_bus.has_input_owner());
    }
    drop(owner.writer);
    owner.server.await.unwrap();
    let (mut successor, observer) = if revoke_while_connected {
        // The input was vacated, not handed over: the observer stays
        // read-only until a client claims it.
        observer.send(steer("observer")).await;
        observer
            .until("observer not promoted", PROMPT, |e| {
                matches!(e, ServerEvent::Error { .. }).then_some(())
            })
            .await;
        let mut successor = Client::connect(&s.app);
        successor.attach(&s.id).await;
        (successor, Some(observer))
    } else {
        // The owner left: the input goes to the client attached next, which
        // gets the owner's place and none of its pending steering.
        observer
            .until("the input handed over", PROMPT, |e| {
                matches!(e, ServerEvent::InputOwnerChanged { .. }).then_some(())
            })
            .await;
        (observer, None)
    };
    // The new owner may query the pending action, but does not inherit its authority.
    successor.send(steer("revoked")).await;
    successor
        .until("pending", PROMPT, |e| {
            matches!(
                e,
                ServerEvent::ChildSteerReceipt {
                    status: Status::Pending,
                    ..
                }
            )
            .then_some(())
        })
        .await;
    release.notify_one();
    let next = tokio::time::timeout(PROMPT, requests.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(!format!("{next:?}").contains("revoked steering text"));
    release.notify_one();
    tokio::time::timeout(PROMPT, child)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    successor
        .until("cancelled", PROMPT, |e| {
            matches!(
                e,
                ServerEvent::ChildSteerReceipt {
                    status: Status::Cancelled,
                    ..
                }
            )
            .then_some(())
        })
        .await;
    assert!(
        requests.try_recv().is_err(),
        "no replacement child or parent turn"
    );
    let record = s.app.store().load(&child_id).await.unwrap();
    assert!(!format!("{:?}", record.messages).contains("revoked steering text"));
    assert!(record.owner_inputs.is_empty());
    successor.send(steer("revoked")).await;
    successor
        .until("terminal receipt for successor", PROMPT, |e| {
            matches!(
                e,
                ServerEvent::ChildSteerReceipt {
                    status: Status::Cancelled,
                    ..
                }
            )
            .then_some(())
        })
        .await;
    assert!(!s.app.turn_running(&s.id));
    if let Some(observer) = observer {
        drop(observer.writer);
        observer.server.await.unwrap();
    }
    drop(successor.writer);
    successor.server.await.unwrap();
}

/// A writer that fell behind joins the run of deltas waiting for it: the
/// client reads fewer, longer deltas with every byte of the text, and the
/// last one has the `seq` of the last delta the bus sent, so a resume after
/// it misses nothing.
#[tokio::test]
async fn a_writer_behind_on_deltas_joins_them_without_losing_any() {
    let (provider, _) = FnProvider::new(|_, _| text("unused"));
    let s = test_session(fake_config(), provider, "dangerous", "").await;
    let mut client = Client::connect(&s.app);
    client.attach(&s.id).await;
    let bus = s.app.get_bus(&s.id).await.expect("the session's bus");
    // Nothing yields here, so the connection's writer runs only after the
    // whole burst is queued.
    let mut sent = String::new();
    for n in 0..5000 {
        let piece = format!("t{n} ");
        sent.push_str(&piece);
        bus.send_in_turn(ServerEvent::AssistantTextDelta { text: piece }, "turn-1");
    }
    let last = bus.last_seq();
    bus.send(ServerEvent::Info {
        message: "burst over".into(),
    });
    client
        .until("the notice", PROMPT, |e| {
            matches!(e, ServerEvent::Info { message } if message == "burst over").then_some(())
        })
        .await;

    let deltas: Vec<_> = client
        .stream()
        .into_iter()
        .filter_map(|event| match event.event {
            rb_ipc::stream::Event::TextDelta { text } => Some((event.seq, text, event.turn_id)),
            _ => None,
        })
        .collect();
    assert!(deltas.len() < 100, "{} deltas", deltas.len());
    let read: String = deltas.iter().map(|(_, text, _)| text.as_str()).collect();
    assert_eq!(read, sent);
    assert_eq!(deltas.last().map(|(seq, _, _)| *seq), Some(last));
    assert!(
        deltas
            .iter()
            .all(|(_, _, turn)| turn.as_deref() == Some("turn-1"))
    );
}

// Regression: while a handoff was fenced every request was refused with a
// plain string, CancelTurn and Shutdown included, so the user could neither
// stop the tool a drain waited on nor tell why typing failed.
#[tokio::test]
async fn a_fenced_handoff_still_cancels_and_reads_and_says_why_it_refuses() {
    let (provider, _) = FnProvider::new(|_, _| text("unused"));
    let s = test_session(fake_config(), provider, "dangerous", "").await;
    let cancel = CancellationToken::new();
    s.app.hold_turn_for_test(&s.id.clone(), cancel.clone());
    let epoch = s.app.begin_handoff().unwrap();
    let mut client = Client::connect(&s.app);

    client
        .send(ClientRequest::SendMessage {
            session_id: s.id.clone(),
            content: "typed during the reload".into(),
            mentions: Vec::new(),
            images: Vec::new(),
        })
        .await;
    let (code, _) = client
        .until("the refusal", PROMPT, |e| match e {
            ServerEvent::Error { code, message } => Some((*code, message.clone())),
            _ => None,
        })
        .await;
    assert_eq!(
        code.0,
        Some(rb_ipc::ErrorCode::HandoffInProgress),
        "{}",
        code.1
    );
    assert!(code.1.contains("reload in progress"), "{}", code.1);

    client
        .send(ClientRequest::CancelTurn {
            session_id: s.id.clone(),
        })
        .await;
    // Read-only requests pass too; by their answer the cancel was handled.
    client.assert_loop_reads().await;
    assert!(cancel.is_cancelled(), "CancelTurn reached the fenced turn");
    s.app.free_turn_for_test(&s.id);
    s.app.reopen_handoff(epoch).unwrap();
}

/// A `/reload` and a `rustbucket server reload` happen inside the daemon that is
/// running: neither starts a process, and so neither can start a second
/// daemon. The engine carries only the permissions component — the one a
/// "regular" session needs — so a reload loads a couple of files, not the
/// whole bundled runtime: the waits below say a reload finished, not that
/// the machine kept up with every plugin.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reload_requests_start_no_process() {
    let (provider, _) = FnProvider::new(|_, _| text("done"));
    let spawns = rb_engine_testing::SpawnLog::new();
    let bundle = rb_engine_testing::bundled_plugins()
        .into_iter()
        .filter(|candidate| candidate.dir_name == "permissions")
        .collect();
    let s = rb_engine_testing::test_session_on(
        fake_config(),
        |config| rb_engine_testing::build_engine_with_exec_over(config, spawns.exec(), bundle),
        provider,
        "regular",
        "",
    )
    .await;
    let mut client = Client::connect(&s.app);
    client.attach(&s.id).await;

    client
        .send(ClientRequest::ReloadPermissions {
            session_id: s.id.clone(),
        })
        .await;
    client
        .until("PermissionsReloaded", PROMPT, |e| {
            matches!(e, ServerEvent::PermissionsReloaded { .. }).then_some(())
        })
        .await;
    client.send(ClientRequest::ReloadDaemonScripts).await;
    client
        .until("DaemonScriptsReloaded", PROMPT, |e| {
            matches!(e, ServerEvent::DaemonScriptsReloaded { .. }).then_some(())
        })
        .await;
    assert!(
        !spawns.started_this_binary(),
        "no daemon started: {:?}",
        spawns.started()
    );
}

#[path = "live_tests.rs"]
mod live_tests;
#[path = "session_lifetime_tests.rs"]
mod session_lifetime_tests;

/// `GetSettings` and `SetSettings` reach the engine and answer with
/// `Settings`, a saved value showing in the second answer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn settings_requests_answer_with_settings() {
    let (provider, _) = FnProvider::new(|_, _| text("done"));
    let s = rb_engine_testing::test_session(fake_config(), provider, "regular", "").await;
    let mut client = Client::connect(&s.app);
    client.attach(&s.id).await;
    let path = "permissions.modes.auto.reviewer.effort".to_string();
    client
        .send(ClientRequest::GetSettings {
            session_id: s.id.clone(),
            paths: vec![path.clone()],
        })
        .await;
    let (before, _) = client
        .until("Settings", PROMPT, |e| match e {
            ServerEvent::Settings { fields, .. } => Some(fields.clone()),
            _ => None,
        })
        .await;
    assert_eq!(before[0].saved, None);
    client
        .send(ClientRequest::SetSettings {
            session_id: s.id.clone(),
            changes: vec![rb_ipc::SettingChange {
                path: path.clone(),
                value: Some(serde_json::json!("high")),
            }],
            paths: vec![path],
        })
        .await;
    let ((fields, error), _) = client
        .until("Settings", PROMPT, |e| match e {
            ServerEvent::Settings { fields, error, .. } => Some((fields.clone(), error.clone())),
            _ => None,
        })
        .await;
    assert_eq!(error, None);
    assert_eq!(fields[0].saved, Some(serde_json::json!("high")));
}
