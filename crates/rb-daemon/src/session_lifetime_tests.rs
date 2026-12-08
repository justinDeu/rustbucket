//! A session lives while a client holds it: the tests that drive the
//! lifetime over the real connection loop.

use super::*;

/// A session over a provider that never answers, so a turn started in it
/// runs until something stops it.
pub(super) async fn stalled_session() -> (TestSession, Arc<tokio::sync::Notify>) {
    let gate = Arc::new(tokio::sync::Notify::new());
    let s = team_session(&gate).await;
    (s, gate)
}

/// A process other than this test's that runs for the test's whole life,
/// for a client that stands for another program.
pub(super) const OTHER_PROCESS: i32 = 1;

/// A client that stands for process `pid`.
pub(super) fn connect_as_process(app: &SharedApp, pid: i32) -> Client {
    Client::connect_with_limits(
        app,
        rb_ipc::ClientKind::Tui,
        ConnLimits {
            fake_peer: Some(pid),
            ..ConnLimits::default()
        },
    )
}

/// Wait until the connection task of `client` ended, teardown included.
pub(super) async fn gone(client: Client) {
    tokio::time::timeout(TEARDOWN, client.server)
        .await
        .expect("the connection winds down")
        .expect("connection task");
}

pub(super) async fn detach(client: &mut Client, session_id: &str) {
    client
        .send(ClientRequest::DetachSession {
            session_id: session_id.to_string(),
        })
        .await;
    client
        .until("DetachAcknowledged", TEARDOWN, |e| {
            matches!(e, ServerEvent::DetachAcknowledged { .. }).then_some(())
        })
        .await;
}

async fn status(client: &mut Client, session_id: &str) -> ServerEvent {
    client
        .send(ClientRequest::GetSessionStatus {
            session_id: session_id.to_string(),
        })
        .await;
    client
        .until("SessionStatus", TEARDOWN, |e| {
            matches!(e, ServerEvent::SessionStatus { .. }).then_some(e.clone())
        })
        .await
        .0
}

/// The last client of a session ends it however it leaves, and ends its
/// turn with it: a connection that closes, and an explicit detach.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_last_client_leaving_ends_the_session_and_its_turn() {
    for detaches in [false, true] {
        let (s, _gate) = stalled_session().await;
        let mut client = Client::connect(&s.app);
        client.attach(&s.id).await;
        client
            .send(ClientRequest::SendMessage {
                session_id: s.id.clone(),
                content: "work".into(),
                mentions: Vec::new(),
                images: Vec::new(),
            })
            .await;
        // The turn holds its slot once its message is in.
        client
            .until("the message", PROMPT, |e| {
                matches!(e, ServerEvent::MessageAdded { .. }).then_some(())
            })
            .await;
        let ServerEvent::SessionStatus { turn, clients, .. } = status(&mut client, &s.id).await
        else {
            unreachable!()
        };
        assert!(turn, "the turn runs");
        assert_eq!(clients, 1);

        if detaches {
            detach(&mut client, &s.id).await;
        } else {
            client.writer.shutdown().await.expect("close write half");
            gone(client).await;
        }
        assert!(s.app.get_bus(&s.id).await.is_none(), "detach={detaches}");
        assert!(s.app.get_session(&s.id).await.is_none());
        assert!(
            !s.app.active_turns().lock().await.contains_key(&s.id),
            "the turn stopped with the session (detach={detaches})"
        );
    }
}

/// While another client holds the session, one leaving ends nothing. The
/// status counts every holder, of any kind.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_second_client_keeps_the_session() {
    let (provider, _) = FnProvider::new(|_, _| text("done"));
    let s = test_session(fake_config(), provider, "regular", "").await;
    let mut tui = Client::connect_as(&s.app, rb_ipc::ClientKind::Tui);
    tui.attach(&s.id).await;
    let mut headless = Client::connect_as(&s.app, rb_ipc::ClientKind::Headless);
    headless.attach(&s.id).await;
    let ServerEvent::SessionStatus { clients, turn, .. } = status(&mut tui, &s.id).await else {
        unreachable!()
    };
    assert_eq!((clients, turn), (2, false));

    tui.writer.shutdown().await.expect("close write half");
    gone(tui).await;
    assert!(
        s.app.get_bus(&s.id).await.is_some(),
        "the headless one holds it"
    );

    detach(&mut headless, &s.id).await;
    assert!(s.app.get_bus(&s.id).await.is_none(), "the last one out");
}

/// A session nobody ever held is not ended because nobody holds it: only a
/// client leaving it is.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_nobody_held_is_left_alone() {
    let (provider, _) = FnProvider::new(|_, _| text("done"));
    let s = test_session(fake_config(), provider, "regular", "").await;
    let mut client = Client::connect(&s.app);
    let ServerEvent::SessionStatus { live, clients, .. } = status(&mut client, &s.id).await else {
        unreachable!()
    };
    assert_eq!((live, clients), (true, 0));
    client.writer.shutdown().await.expect("close write half");
    gone(client).await;
    assert!(s.app.get_bus(&s.id).await.is_some());
}

/// A connection that ends because the daemon shuts down (a handoff is one
/// way) ends no session: the daemon saves them, or hands them over.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_daemon_that_shuts_down_ends_no_session() {
    let (provider, _) = FnProvider::new(|_, _| text("done"));
    let s = test_session(fake_config(), provider, "regular", "").await;
    let (client_end, server_end) = UnixStream::pair().expect("socket pair");
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let shutdown_tx = Arc::new(shutdown_tx);
    let server = {
        let app = s.app.clone();
        let shutdown_tx = shutdown_tx.clone();
        tokio::spawn(async move {
            let _ = handle_connection(
                server_end,
                app.clone(),
                shutdown_tx,
                shutdown_rx,
                app.active_turns(),
                Arc::new(AtomicUsize::new(1)),
                Arc::from("0.1.0+test"),
                ConnLimits::default(),
            )
            .await;
        })
    };
    let (read, writer) = client_end.into_split();
    let mut client = Client {
        lines: BufReader::new(read).lines(),
        writer,
        server,
        said_hello: false,
        kind: rb_ipc::ClientKind::Tui,
        instance: None,
        next_id: 0,
        pending: Default::default(),
        resolver: Default::default(),
        raw: Vec::new(),
    };
    client.attach(&s.id).await;

    shutdown_tx.send(true).expect("shutdown");
    gone(client).await;
    let bus = s.app.get_bus(&s.id).await.expect("still live");
    assert_eq!(bus.holder_count(), 0, "the connection let go of it");
}

/// A client the daemon cut off for not reading is likely to come back: the
/// session it was the last to hold waits for it, with its input kept for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_cut_off_for_not_reading_gets_its_session_back() {
    let (provider, _) = FnProvider::new(|_, _| text("done"));
    let s = test_session(fake_config(), provider, "regular", "").await;
    let limits = ConnLimits {
        queued_small: 64 * 1024,
        // A fallback when the process cannot be watched: it can be here.
        reclaim: rb_testing::HANG_LIMIT,
        ..ConnLimits::default()
    };
    let mut stalled = Client::connect_with_limits(&s.app, rb_ipc::ClientKind::Tui, limits);
    stalled.instance = Some("tui-1".into());
    stalled.attach(&s.id).await;
    // It reads no more: the socket fills, then the queue behind it.
    let bus = s.app.get_bus(&s.id).await.expect("bus");
    let big = "x".repeat(16 * 1024);
    for _ in 0..256 {
        bus.send(ServerEvent::Info {
            message: big.clone(),
        });
    }
    gone(stalled).await;
    // Its process (this one) lives: a hold keeps the session for it.
    let bus = s.app.get_bus(&s.id).await.expect("kept for its client");
    assert_eq!((bus.holder_count(), bus.client_count()), (1, 0));

    // Another program attaches first, and reads only: the input waits for
    // the one that owned it. Its leaving ends nothing: the hold is not its.
    let mut other = connect_as_process(&s.app, OTHER_PROCESS);
    other.instance = Some("tui-2".into());
    other.attach(&s.id).await;
    detach(&mut other, &s.id).await;
    assert_eq!(bus.holder_count(), 1, "the hold stays for its process");
    other.attach(&s.id).await;
    // The process it was kept for comes back and takes it over.
    let mut back = Client::connect_as(&s.app, rb_ipc::ClientKind::Tui);
    back.instance = Some("tui-1".into());
    back.send(ClientRequest::AttachSession {
        session_id: s.id.clone(),
    })
    .await;
    let (owner, _) = back
        .until("AttachAccepted", PROMPT, |e| match e {
            ServerEvent::AttachAccepted { is_input_owner, .. } => Some(*is_input_owner),
            _ => None,
        })
        .await;
    assert!(owner, "the client that was cut off owns the input again");
    // The clients that came hold it now, and the last one out ends it.
    detach(&mut other, &s.id).await;
    assert!(s.app.get_bus(&s.id).await.is_some());
    detach(&mut back, &s.id).await;
    assert!(s.app.get_bus(&s.id).await.is_none());
}

/// Resume is for a session nobody holds. One another client holds is
/// refused, with the way to watch it. The connection's own session, opened
/// again, and a live one with no client are not.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resuming_a_session_another_client_holds_is_refused() {
    let (provider, _) = FnProvider::new(|_, _| text("done"));
    let s = test_session(fake_config(), provider, "regular", "").await;
    s.app.store().save(&*s.handle.lock().await).await.unwrap();
    let record = s.handle.lock().await.clone();
    let open = |id: &str| ClientRequest::OpenSession {
        resume: Some(id.to_string()),
        provider: record.provider_name.clone(),
        model: record.model_name.clone(),
        cwd: s.work.to_string_lossy().into_owned(),
        add_dirs: Vec::new(),
        plugin_dirs: Vec::new(),
        trust_workspace: false,
        grants: Vec::new(),
        session_id: None,
        selection_override: None,
        self_dev: false,
        dangerous: false,
        unlock: false,
    };
    let opened = |e: &ServerEvent| match e {
        ServerEvent::SessionOpened { .. } => Some(Ok(())),
        ServerEvent::Error { message, .. } => Some(Err(message.clone())),
        _ => None,
    };

    // Live, and nobody holds it: resumed.
    let mut holder = connect_as_process(&s.app, OTHER_PROCESS);
    holder.send(open(&s.id)).await;
    let (result, _) = holder.until("the open", TEARDOWN, opened).await;
    result.expect("a live session nobody holds is resumed");

    let mut other = Client::connect(&s.app);
    other.send(open(&s.id)).await;
    let (result, _) = other.until("the refusal", TEARDOWN, opened).await;
    let message = result.expect_err("held by another client");
    assert!(
        message.contains(&format!("rustbucket attach {}", s.id)),
        "{message}"
    );

    // The holder opens its own session again.
    holder.send(open(&s.id)).await;
    let (result, _) = holder.until("the reopen", TEARDOWN, opened).await;
    result.expect("its own session");
}

/// Attach is for a live session. One that is not says how to resume it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn attaching_to_a_session_that_is_not_live_points_to_resume() {
    let (provider, _) = FnProvider::new(|_, _| text("done"));
    let s = test_session(fake_config(), provider, "regular", "").await;
    let mut client = Client::connect(&s.app);
    client
        .send(ClientRequest::AttachSession {
            session_id: "gone-session".into(),
        })
        .await;
    let (reason, _) = client
        .until("AttachRejected", PROMPT, |e| match e {
            ServerEvent::AttachRejected { reason, .. } => Some(reason.clone()),
            _ => None,
        })
        .await;
    assert!(
        reason.contains("rustbucket --resume gone-session"),
        "{reason}"
    );
}

/// Spawn a child of `s` that runs until `gate` opens, and wait until it is
/// live. Returns the child's id and the spawn's task.
pub(super) async fn live_child(
    s: &TestSession,
    owner: &mut Client,
) -> (
    String,
    tokio::task::JoinHandle<anyhow::Result<rb_agent::agents::SpawnResult>>,
) {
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
        surface: rb_agent::agents::SpawnSurface::Inline,
        workspace_roots: Vec::new(),
        parent_tool_use_id: None,
        output_schema: None,
        isolation: None,
    };
    let app = s.app.clone();
    let task = tokio::spawn(async move { app.spawn_child(request).await });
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
    .expect("the child is live");
    (child_id, task)
}

/// A child lives and dies with its parent, never with its viewers: a view
/// of it that ends, and a client on its own bus that leaves, end nothing.
/// The parent's last client leaving ends both.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_child_ends_with_its_parent_not_with_its_viewers() {
    let (s, _gate) = stalled_session().await;
    let mut owner = Client::connect(&s.app);
    owner.attach(&s.id).await;
    let (child, task) = live_child(&s, &mut owner).await;

    owner
        .send(ClientRequest::WatchChild {
            observer_id: "view".into(),
            parent_session_id: s.id.clone(),
            child_session_id: child.clone(),
        })
        .await;
    owner
        .until("snapshot", PROMPT, |e| {
            matches!(e, ServerEvent::ChildObservation { snapshot: true, .. }).then_some(())
        })
        .await;
    owner
        .send(ClientRequest::UnwatchChild {
            observer_id: "view".into(),
        })
        .await;
    owner.assert_loop_reads().await;
    assert!(s.app.get_runtime(&child).await.is_some(), "the view ended");

    // A client on the child's own bus, its only one, leaves. (Over the
    // socket an attach waits for the record the child's turn holds, so the
    // bus is joined directly.)
    let (tx, _rx) = mpsc::unbounded_channel();
    let direct = s
        .app
        .attach_as(&child, tx, rb_ipc::ClientKind::Tui)
        .await
        .expect("the child's bus");
    assert_eq!(
        s.app.release_client(&child, direct.client_id).await,
        rb_engine::Release::Kept
    );
    assert!(
        s.app.get_runtime(&child).await.is_some(),
        "a client on the child's bus left"
    );
    assert!(!task.is_finished());

    detach(&mut owner, &s.id).await;
    assert!(s.app.get_bus(&s.id).await.is_none(), "the parent ended");
    let spawned = tokio::time::timeout(TEARDOWN, task)
        .await
        .expect("the child stops with its parent")
        .expect("spawn task");
    drop(spawned);
}

/// A connection that asked to close its session when it ends holds it until
/// then, attached or not: `mcp serve` detaches from the session it made, and
/// a client that attaches to it and leaves meanwhile does not end it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_connection_that_owns_its_session_holds_it_while_detached() {
    let (provider, _) = FnProvider::new(|_, _| text("done"));
    let s = test_session(fake_config(), provider, "regular", "").await;
    let mut serve = Client::connect_as(&s.app, rb_ipc::ClientKind::Headless);
    serve.attach(&s.id).await;
    serve
        .send(ClientRequest::CloseSessionOnDisconnect {
            session_id: s.id.clone(),
        })
        .await;
    serve.assert_loop_reads().await;
    detach(&mut serve, &s.id).await;
    assert!(s.app.get_bus(&s.id).await.is_some(), "its owner holds it");

    let mut watcher = Client::connect_as(&s.app, rb_ipc::ClientKind::Tui);
    watcher.attach(&s.id).await;
    detach(&mut watcher, &s.id).await;
    assert!(s.app.get_bus(&s.id).await.is_some(), "a watcher left");

    serve.writer.shutdown().await.expect("close write half");
    gone(serve).await;
    assert!(
        s.app.get_bus(&s.id).await.is_none(),
        "it goes with its owner"
    );
}

/// The status names what runs for a session besides its turn, which ending
/// it stops.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_status_counts_the_work_ending_a_session_stops() {
    let (s, _gate) = stalled_session().await;
    let mut owner = Client::connect(&s.app);
    owner.attach(&s.id).await;
    owner
        .send(ClientRequest::CreateTeamFromTemplate {
            session_id: s.id.clone(),
            template: "duo".into(),
            name: Some("pair".into()),
            task: None,
        })
        .await;
    owner
        .until("the team", PROMPT, |e| {
            matches!(e, ServerEvent::TeamCreated { .. }).then_some(())
        })
        .await;
    let ServerEvent::SessionStatus {
        busy, turn, work, ..
    } = status(&mut owner, &s.id).await
    else {
        unreachable!()
    };
    assert!(busy && !turn);
    assert_eq!(
        work,
        rb_ipc::SessionWork {
            teams: 1,
            ..Default::default()
        }
    );
}

/// A child that finishes while it is watched sends its last words to the
/// view before the view ends, and the end is all that happens: the parent
/// stays, and so does its client's hold on it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_finished_childs_view_gets_its_last_words_then_ends() {
    let (s, gate) = stalled_session().await;
    let mut owner = Client::connect(&s.app);
    owner.attach(&s.id).await;
    let (child, task) = live_child(&s, &mut owner).await;
    owner
        .send(ClientRequest::WatchChild {
            observer_id: "view".into(),
            parent_session_id: s.id.clone(),
            child_session_id: child.clone(),
        })
        .await;
    owner
        .until("snapshot", PROMPT, |e| {
            matches!(e, ServerEvent::ChildObservation { snapshot: true, .. }).then_some(())
        })
        .await;

    gate.notify_one();
    tokio::time::timeout(PROMPT, task)
        .await
        .expect("the child finishes")
        .expect("spawn task")
        .expect("spawned");
    let (_, before) = owner
        .until("the end of the view", PROMPT, |e| {
            matches!(e, ServerEvent::ChildObservation { ended: true, .. }).then_some(())
        })
        .await;
    let last_words = before.iter().any(|event| match event {
        ServerEvent::ChildObservation { events, .. } => events.iter().any(|e| {
            matches!(e, ServerEvent::AssistantMessageFinished { message }
                if message.role == rb_ipc::Role::Assistant
                    && message.content.iter().any(|b| matches!(b,
                        rb_ipc::ContentBlock::Text { text } if text == "ack")))
        }),
        _ => false,
    });
    assert!(
        last_words,
        "the final message came before the end: {before:?}"
    );
    assert!(
        !before
            .iter()
            .any(|e| matches!(e, ServerEvent::ChildObservationRejected { .. })),
        "{before:?}"
    );
    let bus = s.app.get_bus(&s.id).await.expect("the parent stays");
    assert_eq!(bus.holder_count(), 1);
}

/// A finished child is viewed from its saved transcript inside the parent's
/// attachment, while the parent's turn runs: the parent's owner gets its
/// last words and the end of the view at once, and the parent is not left.
/// A client that does not own the parent's input, and a saved session that
/// is no descendant of the parent, are refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_finished_child_is_viewed_from_its_saved_transcript() {
    let (s, gate) = stalled_session().await;
    let mut owner = Client::connect(&s.app);
    owner.attach(&s.id).await;
    let (child, task) = live_child(&s, &mut owner).await;
    gate.notify_one();
    tokio::time::timeout(PROMPT, task)
        .await
        .expect("the child finishes")
        .expect("spawn task")
        .expect("spawned");
    // A second client reads along; its attach waits for no turn yet.
    let mut reader = Client::connect(&s.app);
    reader.attach(&s.id).await;
    // The parent's own turn runs now, waiting on the provider.
    owner
        .send(ClientRequest::SendMessage {
            session_id: s.id.clone(),
            content: "work".into(),
            mentions: Vec::new(),
            images: Vec::new(),
        })
        .await;
    owner
        .until("the parent's turn", PROMPT, |e| {
            matches!(e, ServerEvent::MessageAdded { .. }).then_some(())
        })
        .await;

    let watch = |observer: &str, child: &str| ClientRequest::WatchChild {
        observer_id: observer.into(),
        parent_session_id: s.id.clone(),
        child_session_id: child.into(),
    };
    owner.send(watch("saved", &child)).await;
    let (events, _) = owner
        .until("the saved view", PROMPT, |e| match e {
            ServerEvent::ChildObservation {
                snapshot: true,
                ended: true,
                events,
                ..
            } => Some(events.clone()),
            _ => None,
        })
        .await;
    assert!(
        events
            .iter()
            .any(|e| matches!(e, ServerEvent::MessageAdded { message }
            if message.role == rb_ipc::Role::Assistant)),
        "{events:?}"
    );
    let bus = s.app.get_bus(&s.id).await.expect("the parent stays");
    assert_eq!(bus.holder_count(), 2);
    assert!(s.app.active_turns().lock().await.contains_key(&s.id));

    // Not the owner of the parent's input.
    reader.send(watch("reader", &child)).await;
    reader
        .until("refused", PROMPT, |e| {
            matches!(e, ServerEvent::ChildObservationRejected { .. }).then_some(())
        })
        .await;
    // Not a descendant.
    let stranger = saved_session(&s.work.to_string_lossy(), "other");
    s.app.store().save(&stranger).await.unwrap();
    owner.send(watch("stranger", &stranger.id)).await;
    owner
        .until("refused", PROMPT, |e| {
            matches!(e, ServerEvent::ChildObservationRejected { .. }).then_some(())
        })
        .await;
}

/// A provider that never answers and counts the requests it got: a turn
/// started on it runs until it is cancelled.
struct Stalls {
    requests: Arc<AtomicUsize>,
    sent: Arc<tokio::sync::Notify>,
}

#[async_trait::async_trait]
impl Provider for Stalls {
    async fn send(&self, _request: ProviderRequest) -> anyhow::Result<ProviderEventStream> {
        self.requests.fetch_add(1, Ordering::SeqCst);
        self.sent.notify_one();
        std::future::pending().await
    }
}

/// A close owns the turn slot: a message queued behind the turn and a wake
/// queued for it start no turn behind the close, which would then tear the
/// session down under it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_close_starts_nothing_that_waited_for_the_turn() {
    let requests = Arc::new(AtomicUsize::new(0));
    let sent = Arc::new(tokio::sync::Notify::new());
    let provider = Arc::new(Stalls {
        requests: requests.clone(),
        sent: sent.clone(),
    });
    let s = test_session(fake_config(), provider, "regular", "").await;
    let mut client = Client::connect(&s.app);
    client.attach(&s.id).await;
    client
        .send(ClientRequest::SendMessage {
            session_id: s.id.clone(),
            content: "work".into(),
            mentions: Vec::new(),
            images: Vec::new(),
        })
        .await;
    // The turn waits on its request.
    tokio::time::timeout(PROMPT, sent.notified())
        .await
        .expect("the request went out");
    client
        .send(submit_input(&s, "later", rb_ipc::Delivery::Queue, "m-2"))
        .await;
    client
        .until("the queued message", PROMPT, |e| {
            matches!(e, ServerEvent::InputAdmitted { .. }).then_some(())
        })
        .await;
    client
        .send(ClientRequest::Inject {
            session_id: s.id.clone(),
            note: rb_schema::hook::NoteSpec::new("ci", "the build is red"),
            wake: true,
            framing: rb_schema::hook::Framing::Reminder,
        })
        .await;
    client.assert_loop_reads().await;

    detach(&mut client, &s.id).await;
    assert_eq!(
        requests.load(Ordering::SeqCst),
        1,
        "no turn after the first"
    );
    assert!(s.app.get_bus(&s.id).await.is_none(), "it ended");
    assert!(!s.app.active_turns().lock().await.contains_key(&s.id));
}

/// The session on show opened again by its own connection (a TUI picking
/// it in `/sessions`) keeps one attachment, not two: the session still ends
/// when that client leaves.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reopening_your_own_session_leaves_one_holder() {
    let (provider, _) = FnProvider::new(|_, _| text("done"));
    let s = test_session(fake_config(), provider, "regular", "").await;
    s.app.store().save(&*s.handle.lock().await).await.unwrap();
    let record = s.handle.lock().await.clone();
    let mut client = Client::connect_as(&s.app, rb_ipc::ClientKind::Tui);
    for _ in 0..2 {
        client
            .send(ClientRequest::OpenSession {
                resume: Some(s.id.clone()),
                provider: record.provider_name.clone(),
                model: record.model_name.clone(),
                cwd: s.work.to_string_lossy().into_owned(),
                add_dirs: Vec::new(),
                plugin_dirs: Vec::new(),
                trust_workspace: false,
                grants: Vec::new(),
                session_id: None,
                selection_override: None,
                self_dev: false,
                dangerous: false,
                unlock: false,
            })
            .await;
        client
            .until("SessionOpened", TEARDOWN, |e| {
                matches!(e, ServerEvent::SessionOpened { .. }).then_some(())
            })
            .await;
    }
    let bus = s.app.get_bus(&s.id).await.expect("live");
    assert_eq!(bus.holder_count(), 1);
    assert!(bus.input_owner().is_some(), "and it owns the input");

    client.writer.shutdown().await.expect("close write half");
    gone(client).await;
    assert!(
        s.app.get_bus(&s.id).await.is_none(),
        "it ended with its client"
    );
}

/// A client that says it comes back (it execs itself after an update)
/// leaves its session held when its connection ends. The next open of it
/// takes the hold over, and the session ends when that client leaves.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_returning_client_finds_its_session_held() {
    let (provider, _) = FnProvider::new(|_, _| text("done"));
    let s = test_session(fake_config(), provider, "regular", "").await;
    s.app.store().save(&*s.handle.lock().await).await.unwrap();
    let record = s.handle.lock().await.clone();
    let mut before = Client::connect_as(&s.app, rb_ipc::ClientKind::Tui);
    before.attach(&s.id).await;
    before.send(ClientRequest::Returning).await;
    before.assert_loop_reads().await;
    before.writer.shutdown().await.expect("close write half");
    gone(before).await;
    let bus = s.app.get_bus(&s.id).await.expect("held for its client");
    assert_eq!((bus.holder_count(), bus.client_count()), (1, 0));

    let mut after = Client::connect_as(&s.app, rb_ipc::ClientKind::Tui);
    after
        .send(ClientRequest::OpenSession {
            resume: Some(s.id.clone()),
            provider: record.provider_name,
            model: record.model_name,
            cwd: s.work.to_string_lossy().into_owned(),
            add_dirs: Vec::new(),
            plugin_dirs: Vec::new(),
            trust_workspace: false,
            grants: Vec::new(),
            session_id: None,
            selection_override: None,
            self_dev: false,
            dangerous: false,
            unlock: false,
        })
        .await;
    after
        .until("SessionOpened", TEARDOWN, |e| {
            matches!(e, ServerEvent::SessionOpened { .. }).then_some(())
        })
        .await;
    assert_eq!(bus.holder_count(), 1, "the hold was taken over");
    detach(&mut after, &s.id).await;
    assert!(s.app.get_bus(&s.id).await.is_none());
}

/// The holds a client that is coming back left go when its process does,
/// and its session ends then.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_holds_of_a_returning_client_go_with_its_process() {
    let (provider, _) = FnProvider::new(|_, _| text("done"));
    let s = test_session(fake_config(), provider, "regular", "").await;
    let (tx, _rx) = mpsc::unbounded_channel();
    let client = s
        .app
        .attach_as(&s.id, tx, rb_ipc::ClientKind::Tui)
        .await
        .unwrap();
    let hold = s
        .app
        .hold_for_return(&s.id, client.client_id, None, None)
        .await
        .expect("a hold");
    let mut process = tokio::process::Command::new("sleep")
        .arg("60")
        .kill_on_drop(true)
        .spawn()
        .expect("spawn sleep");
    let pid = process.id().map(|pid| pid as i32);
    let released = tokio::spawn(release_when_gone(
        Arc::downgrade(&s.app),
        vec![(s.id.clone(), hold)],
        pid,
        rb_testing::HANG_LIMIT,
    ));
    assert!(s.app.get_bus(&s.id).await.is_some(), "held while it runs");
    process.start_kill().expect("kill");
    let _ = process.wait().await;
    tokio::time::timeout(TEARDOWN, released)
        .await
        .expect("the holds went")
        .expect("task");
    assert!(
        s.app.get_bus(&s.id).await.is_none(),
        "and the session with them"
    );
}

/// A session whose last client left while a swap held admission closed is
/// kept for the next daemon. When the swap rolls back and this daemon opens
/// again, it ends.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_left_during_a_fence_ends_when_the_swap_rolls_back() {
    let (provider, _) = FnProvider::new(|_, _| text("done"));
    let s = test_session(fake_config(), provider, "regular", "").await;
    let mut client = Client::connect(&s.app);
    client.attach(&s.id).await;
    let epoch = s.app.begin_handoff().expect("fence");
    detach(&mut client, &s.id).await;
    assert!(
        s.app.get_bus(&s.id).await.is_some(),
        "kept across the fence"
    );

    s.app.reopen_handoff(epoch).expect("roll back");
    tokio::time::timeout(TEARDOWN, async {
        while s.app.get_bus(&s.id).await.is_some() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("it ended once admission opened");
}

/// A client of the same process (one that execs itself and reconnects
/// before its old connection let go) is not another client: its resume of
/// the session goes ahead.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_of_the_same_process_may_resume_its_session() {
    let (provider, _) = FnProvider::new(|_, _| text("done"));
    let s = test_session(fake_config(), provider, "regular", "").await;
    s.app.store().save(&*s.handle.lock().await).await.unwrap();
    let record = s.handle.lock().await.clone();
    let mut old = Client::connect_as(&s.app, rb_ipc::ClientKind::Tui);
    old.attach(&s.id).await;
    let mut new = Client::connect_as(&s.app, rb_ipc::ClientKind::Tui);
    new.send(ClientRequest::OpenSession {
        resume: Some(s.id.clone()),
        provider: record.provider_name,
        model: record.model_name,
        cwd: s.work.to_string_lossy().into_owned(),
        add_dirs: Vec::new(),
        plugin_dirs: Vec::new(),
        trust_workspace: false,
        grants: Vec::new(),
        session_id: None,
        selection_override: None,
        self_dev: false,
        dangerous: false,
        unlock: false,
    })
    .await;
    let (opened, _) = new
        .until("the open", TEARDOWN, |e| match e {
            ServerEvent::SessionOpened { .. } => Some(true),
            ServerEvent::Error { .. } => Some(false),
            _ => None,
        })
        .await;
    assert!(opened, "the same process is not another client");
}

/// A session a connection owned closes with it even when a swap's fence
/// refused the close then: once the swap rolls back and admission opens.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_owned_session_left_during_a_fence_closes_after_the_rollback() {
    let (provider, _) = FnProvider::new(|_, _| text("done"));
    let s = test_session(fake_config(), provider, "regular", "").await;
    let mut owner = Client::connect_as(&s.app, rb_ipc::ClientKind::Headless);
    owner
        .send(ClientRequest::CloseSessionOnDisconnect {
            session_id: s.id.clone(),
        })
        .await;
    owner.assert_loop_reads().await;
    let epoch = s.app.begin_handoff().expect("fence");
    owner.writer.shutdown().await.expect("close write half");
    gone(owner).await;
    assert!(
        s.app.get_bus(&s.id).await.is_some(),
        "refused under the fence"
    );

    s.app.reopen_handoff(epoch).expect("roll back");
    tokio::time::timeout(TEARDOWN, async {
        while s.app.get_bus(&s.id).await.is_some() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("it closed once admission opened");
}

/// A peer the daemon cannot see (another pid namespace) reports pid 0:
/// that names no process.
#[test]
fn a_peer_pid_of_zero_is_unknown() {
    assert_eq!(known_pid(Some(0)), None);
    assert_eq!(known_pid(Some(-1)), None);
    assert_eq!(known_pid(None), None);
    assert_eq!(known_pid(Some(42)), Some(42));
}

/// What a session's lifetime defers (a close after a swap's fence opens, the
/// holds of a client that is coming back) holds no engine while it waits: it
/// never keeps the engine alive past its owner, nor writes after it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deferred_lifetime_work_does_not_keep_the_engine() {
    let (provider, _) = FnProvider::new(|_, _| text("done"));
    let s = test_session(fake_config(), provider, "regular", "").await;
    let (tx, _rx) = mpsc::unbounded_channel();
    let client = s
        .app
        .attach_as(&s.id, tx, rb_ipc::ClientKind::Tui)
        .await
        .unwrap();
    let before = Arc::strong_count(&s.app);

    // A close deferred to a fence's end.
    let epoch = s.app.begin_handoff().expect("fence");
    release(&s.app, &s.id, client.client_id).await;
    assert!(s.app.get_bus(&s.id).await.is_some(), "deferred");
    assert_eq!(
        Arc::strong_count(&s.app),
        before,
        "the wait holds no engine"
    );

    // Holds waiting for a process that runs (this one).
    let gone = tokio::spawn(release_when_gone(
        Arc::downgrade(&s.app),
        Vec::new(),
        i32::try_from(std::process::id()).ok(),
        rb_testing::HANG_LIMIT,
    ));
    assert_eq!(Arc::strong_count(&s.app), before, "neither does this one");
    gone.abort();
    // The rollback runs the deferred close; the test waits for it to end.
    s.app.reopen_handoff(epoch).expect("reopen");
    tokio::time::timeout(TEARDOWN, async {
        while s.app.get_bus(&s.id).await.is_some() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the deferred close ran");
}
