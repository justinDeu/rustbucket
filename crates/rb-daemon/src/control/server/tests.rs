use super::*;
use std::sync::atomic::{AtomicU32, Ordering};

fn setup() -> (AppConfig, SharedApp) {
    let config = rb_engine_testing::fake_config();
    let app = rb_engine::Engine::builder(config.paths.clone(), config.settings.clone())
        .bundled_plugins(rb_engine_testing::bundled_plugins())
        .build()
        .unwrap();
    std::fs::create_dir_all(&config.paths.data_dir).unwrap();
    (config, std::sync::Arc::new(app))
}

/// The processes of a swap, faked: the probe describes any file as a
/// candidate of this build's protocol, and the supervisor is a `sleep`.
struct Fake {
    supervisor: StdMutex<Option<std::process::Child>>,
    started: AtomicU32,
}

impl Fake {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            supervisor: StdMutex::new(None),
            started: AtomicU32::new(0),
        })
    }

    fn kill_supervisor(&self) {
        if let Some(mut child) = self.supervisor.lock().unwrap().take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for Fake {
    fn drop(&mut self) {
        self.kill_supervisor();
    }
}

#[async_trait::async_trait]
impl SwapProcesses for Fake {
    async fn describe(&self, binary: &Path) -> Result<VerifiedCandidate> {
        Ok(VerifiedCandidate {
            path: binary.to_path_buf(),
            sha256: binary_sha256(binary)?,
            protocol: rb_ipc::PROTOCOL_VERSION,
            provenance: "test".into(),
            reversible_checkpoint_format: FORMAT.into(),
            build: "0.1.0+next".into(),
        })
    }

    fn start_supervisor(&self, _plan: &Path) -> Result<u32> {
        let child = std::process::Command::new("sleep").arg("30").spawn()?;
        let pid = child.id();
        *self.supervisor.lock().unwrap() = Some(child);
        self.started.fetch_add(1, Ordering::SeqCst);
        Ok(pid)
    }
}

/// A control endpoint served the way the daemon serves it: each connection
/// in its own task.
async fn served(
    fake: &Arc<Fake>,
) -> (
    AppConfig,
    SharedApp,
    Arc<Shared>,
    tokio::task::JoinHandle<()>,
) {
    let (config, app) = setup();
    let processes: Arc<dyn SwapProcesses> = fake.clone();
    let (control, events) = Control::open(&config, &app, "0.1.0+test", Some(processes))
        .await
        .unwrap();
    let shared = control.shared.clone();
    let server = tokio::spawn(async move {
        let _events = events;
        while let Ok((stream, _)) = control.listener.accept().await {
            control.serve(stream);
        }
    });
    (config, app, shared, server)
}

async fn ask(shared: &Arc<Shared>, request: Request) -> Result<Response> {
    shared
        .dispatch(request, None)
        .await
        .map(|(response, _)| response)
}

/// A candidate binary: any file with bytes other than the test binary's.
fn candidate(config: &AppConfig) -> PathBuf {
    let path = config.paths.data_dir.join("candidate");
    std::fs::write(&path, b"a newer build").unwrap();
    path
}

/// The installer record, naming `binary` as the installed binary.
fn record_install(config: &AppConfig, binary: &Path) {
    InstallerRecord {
        source: "https://example.org".into(),
        channel: "main".into(),
        install: Some(binary.to_path_buf()),
    }
    .write(&config.paths.data_dir)
    .unwrap();
}

fn write_journal(config: &AppConfig, generation: u64, phase: Phase) {
    let root = config.paths.data_dir.join("handoff");
    let binary = |name: &str| VerifiedCandidate {
        path: root.join(name),
        sha256: "0".repeat(64),
        protocol: rb_ipc::PROTOCOL_VERSION,
        provenance: "test".into(),
        reversible_checkpoint_format: FORMAT.into(),
        build: String::new(),
    };
    write_json(
        &root.join("journal.json"),
        &Journal {
            version: 1,
            generation,
            phase,
            old: binary("old"),
            candidate: binary("candidate"),
            checkpoint: None,
            failure: None,
            diagnostics: Vec::new(),
        },
    )
    .unwrap();
}

fn read_journal(config: &AppConfig) -> Journal {
    read_json(&config.paths.data_dir.join("handoff/journal.json"))
        .unwrap()
        .unwrap()
}

async fn until(what: &str, mut done: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while !done() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
}

#[tokio::test]
async fn ordinary_control_is_private_lightweight_and_removed_on_shutdown() {
    let (config, app) = setup();
    let (control, _events) = Control::open(&config, &app, "b", None).await.unwrap();
    let path = control.socket_path.clone();
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert!(
        control.shared.state().identity.sha256.is_empty(),
        "ordinary startup must not hash the executable"
    );
    let Response::Status(status) = ask(&control.shared, Request::Status).await.unwrap() else {
        panic!("status response required");
    };
    assert_eq!(status.pid, std::process::id());
    assert_eq!(status.generation, 0);
    assert!(!status.dormant && !status.fenced && !status.draining);
    assert!(
        Control::open(&config, &app, "b", None).await.is_err(),
        "a live control socket must not be replaced"
    );
    drop(control);
    assert!(!path.exists());
}

// The drain has no timeout: it waits for admitted work, says what it waits
// for, and once it is over the plan is written and the supervisor starts.
#[tokio::test]
async fn a_swap_drains_reports_its_wait_set_and_hands_over() {
    let fake = Fake::new();
    let (config, app, _shared, server) = served(&fake).await;
    let held = app.admit_mutation().unwrap();
    let socket = config.socket_path.clone();
    let binary = candidate(&config);
    let seen = Arc::new(StdMutex::new(Vec::new()));
    let swap = tokio::spawn({
        let seen = seen.clone();
        async move {
            call_streaming(
                &socket,
                Request::Swap(SwapRequest {
                    binary,
                    kind: SwapKind::Selfdev,
                }),
                move |event| seen.lock().unwrap().push(event),
            )
            .await
        }
    });
    until("the wait set to name the held work", || {
        seen.lock()
            .unwrap()
            .iter()
            .any(|event| matches!(event, SwapEvent::Waiting { wait, .. } if !wait.is_empty()))
    })
    .await;
    assert!(app.admit_mutation().is_err(), "nothing new starts");
    assert_eq!(fake.started.load(Ordering::SeqCst), 0);
    drop(held);
    assert!(matches!(swap.await.unwrap().unwrap(), Response::Ok));
    let events = seen.lock().unwrap().clone();
    assert!(matches!(events[0], SwapEvent::Requested { .. }));
    assert!(matches!(events.last(), Some(SwapEvent::Switching { .. })));
    assert_eq!(fake.started.load(Ordering::SeqCst), 1);
    let plan: SwapPlan = read_json(&plan_path(&config.paths.data_dir))
        .unwrap()
        .unwrap();
    assert_eq!(plan.generation, 1);
    assert_eq!(plan.requested_by, vec![SwapRequester::Cli]);
    let Response::Status(status) = call(&config.socket_path, Request::Status).await.unwrap() else {
        panic!("status")
    };
    assert!(status.fenced && status.draining);
    // The supervisor's own drain finds the daemon drained.
    assert!(matches!(
        call(&config.socket_path, Request::Drain { generation: 1 })
            .await
            .unwrap(),
        Response::Ok
    ));
    fake.kill_supervisor();
    server.abort();
}

// A restart is a one-time request. Cancelling it must not leave an
// instruction to restart later, even when the binary is the installed one.
#[tokio::test]
async fn cancelling_a_server_restart_never_schedules_an_update() {
    let fake = Fake::new();
    let (config, app, shared, server) = served(&fake).await;
    let held = app.admit_mutation().unwrap();
    let socket = config.socket_path.clone();
    let binary = candidate(&config);
    record_install(&config, &binary);
    let swap = tokio::spawn(async move {
        call_streaming(
            &socket,
            Request::Swap(SwapRequest {
                binary,
                kind: SwapKind::Restart,
            }),
            |_| {},
        )
        .await
    });
    until("the restart to drain", || shared.state().swap.is_some()).await;
    ask(&shared, Request::Cancel { generation: 1 })
        .await
        .unwrap();
    let error = swap.await.unwrap().unwrap_err();
    assert_eq!(
        Refusal::of(&error).map(|r| r.blocker),
        Some(Blocker::Cancelled)
    );
    until("the restart to finish", || shared.state().swap.is_none()).await;
    assert!(app.admit_mutation().is_ok());
    assert!(!pending_path(&config.paths.data_dir).exists());
    assert_eq!(fake.started.load(Ordering::SeqCst), 0);
    drop(held);
    server.abort();
}

// Ctrl-C in `rustbucket update`: the drain stops, the daemon reopens, and the
// installed update waits for an idle window.
#[tokio::test]
async fn a_cancelled_update_reopens_and_stays_pending() {
    let fake = Fake::new();
    let (config, app, shared, server) = served(&fake).await;
    let held = app.admit_mutation().unwrap();
    let socket = config.socket_path.clone();
    let binary = candidate(&config);
    record_install(&config, &binary);
    let install = binary.clone();
    let swap = tokio::spawn(async move {
        call_streaming(
            &socket,
            Request::Swap(SwapRequest {
                binary,
                kind: SwapKind::Update {
                    install,
                    sequence: Some(1412),
                },
            }),
            |_| {},
        )
        .await
    });
    until("the swap to drain", || shared.state().swap.is_some()).await;
    ask(&shared, Request::Cancel { generation: 1 })
        .await
        .unwrap();
    let error = swap.await.unwrap().unwrap_err();
    assert_eq!(
        Refusal::of(&error).map(|r| r.blocker),
        Some(Blocker::Cancelled)
    );
    until("admission to reopen", || app.admit_mutation().is_ok()).await;
    let pending: PendingSwap = read_json(&pending_path(&config.paths.data_dir))
        .unwrap()
        .unwrap();
    assert!(matches!(
        pending.request.kind,
        SwapKind::Update {
            sequence: Some(1412),
            ..
        }
    ));
    assert_eq!(fake.started.load(Ordering::SeqCst), 0);
    drop(held);
    server.abort();
}

// A cancelled update of a binary no installer record names writes no
// pending file: the daemon would refuse it at the idle window, so the CLI
// reports the daemon unchanged instead.
#[tokio::test]
async fn a_cancelled_update_of_an_unrecorded_binary_is_not_pending() {
    let fake = Fake::new();
    let (config, app, shared, server) = served(&fake).await;
    let binary = candidate(&config);
    let described = fake.describe(&binary).await.unwrap();
    let epoch = app.begin_handoff().unwrap();
    let (events, _) = broadcast::channel(8);
    shared.state().swap = Some(Swap {
        generation: 1,
        candidate: described,
        kind: SwapKind::Update {
            install: binary.clone(),
            sequence: Some(1412),
        },
        requested_by: vec![SwapRequester::Cli],
        superseded: Vec::new(),
        cancel: CancellationToken::new(),
        handing: false,
        events,
    });
    assert!(matches!(
        ask(&shared, Request::Cancel { generation: 1 })
            .await
            .unwrap(),
        Response::Ok
    ));
    shared.after_drain(1, epoch, Ok(())).await;
    assert!(shared.state().swap.is_none());
    assert!(app.admit_mutation().is_ok(), "the daemon reopened");
    assert!(
        read_json::<PendingSwap>(&pending_path(&config.paths.data_dir))
            .unwrap()
            .is_none(),
        "a pending file the daemon would refuse"
    );
    server.abort();
}

// A cancel that comes after the drain finished, before the supervisor starts,
// wins: the daemon reopens, no supervisor starts, and the update stays
// pending for an idle window.
#[tokio::test]
async fn a_cancel_after_the_drain_wins_against_the_hand_over() {
    let fake = Fake::new();
    let (config, app, shared, server) = served(&fake).await;
    let binary = candidate(&config);
    record_install(&config, &binary);
    let described = fake.describe(&binary).await.unwrap();
    let epoch = app.begin_handoff().unwrap();
    let (events, _) = broadcast::channel(8);
    shared.state().swap = Some(Swap {
        generation: 1,
        candidate: described,
        kind: SwapKind::Update {
            install: binary.clone(),
            sequence: Some(1412),
        },
        requested_by: vec![SwapRequester::Cli],
        superseded: Vec::new(),
        cancel: CancellationToken::new(),
        handing: false,
        events,
    });
    // The drain is over; the owner's cancel lands before the hand-over.
    assert!(matches!(
        ask(&shared, Request::Cancel { generation: 1 })
            .await
            .unwrap(),
        Response::Ok
    ));
    shared.after_drain(1, epoch, Ok(())).await;
    assert_eq!(fake.started.load(Ordering::SeqCst), 0, "no supervisor");
    assert!(shared.state().swap.is_none());
    assert!(app.admit_mutation().is_ok(), "the daemon reopened");
    let pending: PendingSwap = read_json(&pending_path(&config.paths.data_dir))
        .unwrap()
        .unwrap();
    assert!(matches!(
        pending.request.kind,
        SwapKind::Update {
            sequence: Some(1412),
            ..
        }
    ));
    server.abort();
}

// `update/pending.json` is a file any write to the data dir could forge: only
// an update or a rollback of the binary the installer record names, with the
// sha256 it was staged with, starts a swap. Anything else is refused for good.
#[tokio::test]
async fn a_pending_update_must_be_the_installed_binary_as_staged() {
    let fake = Fake::new();
    let (config, _app, shared, server) = served(&fake).await;
    let data = config.paths.data_dir.clone();
    let binary = candidate(&config);
    let sha256 = binary_sha256(&binary).unwrap();
    let pending = |binary: &Path, kind: SwapKind, sha256: &str| PendingSwap {
        request: SwapRequest {
            binary: binary.to_path_buf(),
            kind,
        },
        sha256: sha256.into(),
        since: 0,
    };
    let update = |install: &Path| SwapKind::Update {
        install: install.to_path_buf(),
        sequence: Some(7),
    };
    let refused = |result: Result<VerifiedCandidate>| {
        let error = result.unwrap_err();
        assert_eq!(
            Refusal::of(&error).map(|r| r.blocker),
            Some(Blocker::Refused),
            "{error:#}"
        );
    };
    // No installer record names the installed binary.
    refused(
        shared
            .pending_candidate(&pending(&binary, update(&binary), &sha256))
            .await,
    );
    InstallerRecord {
        source: "https://example.org".into(),
        channel: "main".into(),
        install: Some(binary.clone()),
    }
    .write(&data)
    .unwrap();
    shared
        .pending_candidate(&pending(&binary, update(&binary), &sha256))
        .await
        .unwrap();
    let rollback = SwapKind::Rollback {
        install: binary.clone(),
    };
    shared
        .pending_candidate(&pending(&binary, rollback, &sha256))
        .await
        .unwrap();
    // A self-dev swap is never pending.
    refused(
        shared
            .pending_candidate(&pending(&binary, SwapKind::Selfdev, &sha256))
            .await,
    );
    // Another binary, as the binary or as the install.
    let other = data.join("other");
    std::fs::write(&other, b"another build").unwrap();
    let other_sha256 = binary_sha256(&other).unwrap();
    refused(
        shared
            .pending_candidate(&pending(&other, update(&other), &other_sha256))
            .await,
    );
    refused(
        shared
            .pending_candidate(&pending(&other, update(&binary), &other_sha256))
            .await,
    );
    // The installed bytes changed since they were staged.
    refused(
        shared
            .pending_candidate(&pending(&binary, update(&binary), &"0".repeat(64)))
            .await,
    );
    server.abort();
}

// A second request while the first drains joins it: one swap, both
// requesters, the newest candidate.
#[tokio::test]
async fn requests_that_arrive_while_a_swap_drains_join_it() {
    let fake = Fake::new();
    let (config, app, shared, server) = served(&fake).await;
    let held = app.admit_mutation().unwrap();
    let first = candidate(&config);
    let candidate_a = fake.describe(&first).await.unwrap();
    let (generation, _) = shared
        .request(
            candidate_a,
            SwapKind::Selfdev,
            SwapRequester::Session {
                session_id: "a".into(),
                call_id: "1".into(),
            },
        )
        .await
        .unwrap();
    let second = config.paths.data_dir.join("newer");
    std::fs::write(&second, b"the newest build").unwrap();
    let candidate_b = fake.describe(&second).await.unwrap();
    let (joined, _) = shared
        .request(
            candidate_b.clone(),
            SwapKind::Selfdev,
            SwapRequester::Session {
                session_id: "b".into(),
                call_id: "2".into(),
            },
        )
        .await
        .unwrap();
    assert_eq!(generation, joined);
    drop(held);
    until("the supervisor to start", || {
        fake.started.load(Ordering::SeqCst) == 1
    })
    .await;
    let plan: SwapPlan = read_json(&plan_path(&config.paths.data_dir))
        .unwrap()
        .unwrap();
    assert_eq!(plan.candidate.sha256, candidate_b.sha256);
    assert_eq!(plan.requested_by.len(), 2);
    fake.kill_supervisor();
    server.abort();
}

// Only a request of the same kind joins a draining swap: an update cannot
// ride a self-dev reload. A session whose candidate a newer one replaced is
// told so with the outcome.
#[tokio::test]
async fn only_requests_of_one_kind_join_and_a_replaced_candidate_is_superseded() {
    let fake = Fake::new();
    let (config, app, shared, server) = served(&fake).await;
    let held = app.admit_mutation().unwrap();
    let first = candidate(&config);
    let candidate_a = fake.describe(&first).await.unwrap();
    let session = |id: &str| SwapRequester::Session {
        session_id: id.into(),
        call_id: "1".into(),
    };
    shared
        .request(candidate_a, SwapKind::Selfdev, session("a"))
        .await
        .unwrap();
    let second = config.paths.data_dir.join("newer");
    std::fs::write(&second, b"the newest build").unwrap();
    let candidate_b = fake.describe(&second).await.unwrap();
    shared
        .request(candidate_b.clone(), SwapKind::Selfdev, session("b"))
        .await
        .unwrap();
    assert_eq!(
        shared.state().swap.as_ref().unwrap().superseded,
        vec!["a".to_string()]
    );
    let update = shared
        .request(
            candidate_b,
            SwapKind::Update {
                install: second.clone(),
                sequence: Some(7),
            },
            SwapRequester::Cli,
        )
        .await
        .unwrap_err();
    assert_eq!(
        Refusal::of(&update).map(|r| r.blocker),
        Some(Blocker::HandoffBusy)
    );
    let generation = shared.state().swap.as_ref().unwrap().generation;
    ask(&shared, Request::Cancel { generation }).await.unwrap();
    until("the swap to end", || shared.state().swap.is_none()).await;
    drop(held);
    server.abort();
}

// A supervisor that dies after the daemon handed over must not leave it
// fenced: the journal is aborted and admission reopens.
#[tokio::test]
async fn a_supervisor_that_dies_reopens_the_daemon() {
    let fake = Fake::new();
    let (config, app, shared, server) = served(&fake).await;
    let binary = candidate(&config);
    let described = fake.describe(&binary).await.unwrap();
    shared
        .request(described, SwapKind::Selfdev, SwapRequester::Cli)
        .await
        .unwrap();
    until("the supervisor to start", || {
        fake.started.load(Ordering::SeqCst) == 1
    })
    .await;
    write_journal(&config, 1, Phase::Checkpointed);
    assert!(app.admit_mutation().is_err());
    fake.kill_supervisor();
    until("the fence to reopen", || app.admit_mutation().is_ok()).await;
    until("the swap to end", || shared.state().swap.is_none()).await;
    let journal = read_journal(&config);
    assert_eq!(journal.phase, Phase::Aborted);
    assert!(journal.failure.unwrap().contains("supervisor exited"));
    assert!(app.handoff_failure().unwrap().contains("supervisor exited"));
    server.abort();
}

// The supervisor's reason is in the journal before it reopens.
#[tokio::test]
async fn reopen_carries_the_journal_failure() {
    let fake = Fake::new();
    let (config, app, shared, server) = served(&fake).await;
    let binary = candidate(&config);
    let described = fake.describe(&binary).await.unwrap();
    shared
        .request(described, SwapKind::Selfdev, SwapRequester::Cli)
        .await
        .unwrap();
    until("the supervisor to start", || {
        fake.started.load(Ordering::SeqCst) == 1
    })
    .await;
    write_journal(&config, 1, Phase::Draining);
    let mut journal = read_journal(&config);
    journal.failure = Some("candidate checkpoint format differs".into());
    write_json(
        &config.paths.data_dir.join("handoff/journal.json"),
        &journal,
    )
    .unwrap();
    ask(&shared, Request::Reopen { generation: 1 })
        .await
        .unwrap();
    assert_eq!(
        app.handoff_failure().as_deref(),
        Some("candidate checkpoint format differs")
    );
    assert!(app.admit_mutation().is_ok());
    fake.kill_supervisor();
    server.abort();
}

#[tokio::test]
async fn a_candidate_the_daemon_runs_already_is_refused_before_anything_fences() {
    let fake = Fake::new();
    let (_config, app, shared, server) = served(&fake).await;
    let running = std::fs::read_link("/proc/self/exe").unwrap();
    assert!(shared.describe(&running, true).await.is_ok());
    let error = shared.describe(&running, false).await.unwrap_err();
    assert_eq!(
        Refusal::of(&error).map(|r| r.blocker),
        Some(Blocker::Refused)
    );
    assert!(app.admit_mutation().is_ok());
    server.abort();
}

#[tokio::test]
async fn an_attested_checkpoint_is_final_for_shutdown() {
    let fake = Fake::new();
    let (config, app) = setup();
    let processes: Arc<dyn SwapProcesses> = fake.clone();
    let (control, _events) = Control::open(&config, &app, "b", Some(processes))
        .await
        .unwrap();
    let binary = candidate(&config);
    let described = fake.describe(&binary).await.unwrap();
    control
        .shared
        .request(described, SwapKind::Selfdev, SwapRequester::Cli)
        .await
        .unwrap();
    until("the supervisor to start", || {
        fake.started.load(Ordering::SeqCst) == 1
    })
    .await;
    assert!(!control.checkpoint_is_final());
    ask(&control.shared, Request::Checkpoint { generation: 1 })
        .await
        .unwrap();
    assert!(control.checkpoint_is_final());
    ask(&control.shared, Request::Reopen { generation: 1 })
        .await
        .unwrap();
    assert!(!control.checkpoint_is_final());
    fake.kill_supervisor();
}

// A supervisor killed between starting the candidate and committing it left
// the candidate dormant and the old daemon gone until a manual recover.
#[tokio::test]
async fn a_dormant_generation_commits_itself_when_its_supervisor_dies() {
    let fake = Fake::new();
    let (config, app, shared, server) = served(&fake).await;
    write_journal(&config, 1, Phase::Ready);
    let sha = read_journal(&config).candidate.sha256;
    let epoch = app.begin_handoff().unwrap();
    {
        // The state a dormant candidate opens with.
        let mut s = shared.state();
        s.dormant = true;
        s.generation = 1;
        s.drained = Some(1);
        s.engine_epoch = Some(epoch);
        s.identity.sha256 = sha;
        s.certificate = Some(Checkpoint {
            digest: "d".into(),
            format: FORMAT.into(),
        });
    }
    let mut supervisor = std::process::Command::new("sleep")
        .arg("30")
        .spawn()
        .unwrap();
    let (response, _) = shared
        .dispatch(
            Request::Ready { generation: 1 },
            Some(supervisor.id() as i32),
        )
        .await
        .unwrap();
    assert!(matches!(response, Response::Ready(_)));
    assert!(app.admit_mutation().is_err(), "dormant until commit");
    supervisor.kill().unwrap();
    supervisor.wait().unwrap();
    until("the generation to commit", || !shared.state().dormant).await;
    assert_eq!(read_journal(&config).phase, Phase::Committed);
    assert!(app.admit_mutation().is_ok());
    assert!(
        shared.state().parked.is_some(),
        "the parked calls wait for the start to finish"
    );
    server.abort();
}

#[test]
fn a_process_the_daemon_started_is_known_by_its_marker() {
    let dir = rb_testing::TestDir::new();
    let mut marked = std::process::Command::new("sleep")
        .arg("30")
        .env(TOOL_MARKER, dir.path())
        .spawn()
        .unwrap();
    let mut other = std::process::Command::new("sleep")
        .arg("30")
        .env(TOOL_MARKER, "/somewhere/else")
        .spawn()
        .unwrap();
    assert!(started_by_daemon(marked.id() as i32, dir.path()));
    assert!(!started_by_daemon(other.id() as i32, dir.path()));
    assert!(!started_by_daemon(std::process::id() as i32, dir.path()));
    for child in [&mut marked, &mut other] {
        child.kill().unwrap();
        child.wait().unwrap();
    }
}

#[test]
fn the_parked_call_reads_the_outcome() {
    let committed = parked_outcome(
        &SwapEvent::Committed {
            generation: 2,
            from_build: "a".into(),
            to_build: "b".into(),
            sessions_kept: 3,
        },
        None,
    );
    assert!(!committed.is_error && committed.text.contains("now runs b"));
    let rolled = parked_outcome(
        &SwapEvent::RolledBack {
            generation: 2,
            phase: SwapPhase::Start,
            reason: "candidate exited: status 101".into(),
            log_tail: vec!["panicked at main.rs".into()],
        },
        None,
    );
    assert!(rolled.is_error);
    assert!(rolled.text.contains("start phase"));
    assert!(rolled.text.contains("status 101"));
    assert!(rolled.text.contains("panicked at main.rs"));
}
