use super::*;
use crate::TurnRunner;
use rb_schema::transcript::{ContentBlock, Role, TranscriptMessage};
use tokio_util::sync::CancellationToken;

/// Start `s`'s turn in the background, holding its slot in `active_turns` as
/// the daemon's turn runner does.
async fn running_turn(
    s: crate::testing::TestSession,
    cancel: CancellationToken,
) -> tokio::task::JoinHandle<crate::testing::TestSession> {
    s.app
        .active_turns
        .lock()
        .await
        .insert(s.id.clone(), cancel.clone());
    tokio::spawn(async move {
        s.send("go", cancel).await;
        s.app.active_turns.lock().await.remove(&s.id);
        s
    })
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

// The drain has no timeout: it waits for the running turn, says so, and
// quiesces once the turn ends. Nothing new starts meanwhile.
#[tokio::test]
async fn a_drain_waits_for_a_running_turn_and_names_it() {
    let dir = rb_testing::TestDir::new();
    let cfg = crate::testing::fake_config_in(&dir, &[]);
    let (provider, requests) = crate::testing::FnProvider::new(|n, _| {
        if n == 0 {
            crate::testing::tool_calls(&[(
                "slow",
                "shell",
                serde_json::json!({"command": "touch started; while [ ! -f gate ]; do sleep 0.01; done; echo finished"}),
            )])
        } else {
            crate::testing::text("done")
        }
    });
    let s = crate::testing::test_session(cfg, provider, "dangerous", "").await;
    let app = s.app.clone();
    let id = s.id.clone();
    let started = s.work.join("started");
    let gate = s.work.join("gate");
    let turn = running_turn(s, CancellationToken::new()).await;
    until("the tool to start", || started.exists()).await;
    let epoch = app.begin_swap().unwrap();
    assert!(app.admit_mutation().is_err(), "nothing new starts");
    let seen = Arc::new(StdMutex::new(Vec::new()));
    let drained = {
        let seen = seen.clone();
        app.drain_swap(epoch, Duration::from_secs(30), move |wait, _| {
            seen.lock().unwrap().push(wait);
        })
    };
    tokio::pin!(drained);
    // The drain names the turn and waits, for as long as the tool runs.
    let named = || {
        seen.lock().unwrap().iter().any(|wait| {
            wait.iter()
                .any(|item| item.kind == WaitKind::Turn && item.session == id)
        })
    };
    tokio::time::timeout(Duration::from_secs(10), async {
        while !named() {
            tokio::select! {
                result = &mut drained => panic!("the drain ended while the turn ran: {result:?}"),
                () = tokio::time::sleep(Duration::from_millis(10)) => {}
            }
        }
    })
    .await
    .expect("the drain names the running turn");
    std::fs::write(&gate, "").unwrap();
    tokio::time::timeout(Duration::from_secs(10), drained)
        .await
        .expect("the drain ends with the turn")
        .unwrap();
    let s = turn.await.unwrap();
    // The turn ran to its end: its tool finished and its last request went.
    assert_eq!(requests.lock().unwrap().len(), 2);
    let results = crate::testing::results_in(&s.handle.lock().await.messages, "slow");
    assert!(results[0].0.contains("finished"), "{results:?}");
    assert!(app.lifecycle.is_quiesced());
    app.reopen_handoff(epoch).unwrap();
    assert!(app.admit_mutation().is_ok());
}

// Input during a drain is taken and waits: a busy daemon would otherwise
// never drain. Once the swap reopens (or a successor starts) it runs.
#[tokio::test]
async fn input_during_a_drain_is_queued_and_runs_after_it() {
    let dir = rb_testing::TestDir::new();
    let cfg = crate::testing::fake_config_in(&dir, &[]);
    let (provider, requests) = crate::testing::FnProvider::new(|_, _| crate::testing::text("ok"));
    let s = crate::testing::test_session(cfg, provider, "dangerous", "").await;
    let epoch = s.app.begin_swap().unwrap();
    let submission = crate::turns::Submission {
        content: "while it drains".into(),
        mentions: vec![],
        images: vec![],
        delivery: rb_ipc::Delivery::Steer,
        client_msg_id: "one".into(),
    };
    let admitted = s.app.submit_input(&s.id, "test", submission).await.unwrap();
    let ServerEvent::InputAdmitted {
        outcome,
        delivery,
        note,
        ..
    } = admitted
    else {
        panic!("admitted: {admitted:?}")
    };
    assert_eq!(outcome, rb_ipc::Admission::Pending);
    assert_eq!(delivery, rb_ipc::Delivery::Queue);
    assert_eq!(note.as_deref(), Some(crate::turns::SWAP_NOTE));
    s.app
        .drain_swap(epoch, Duration::from_secs(30), |_, _| {})
        .await
        .unwrap();
    assert_eq!(s.app.queued_inputs(&s.id).len(), 1);
    assert!(requests.lock().unwrap().is_empty());
    // After the drain closed, input is refused: the client keeps it and
    // sends it to the daemon that comes next.
    let late = crate::turns::Submission {
        content: "too late".into(),
        mentions: vec![],
        images: vec![],
        delivery: rb_ipc::Delivery::Queue,
        client_msg_id: "two".into(),
    };
    assert!(s.app.submit_input(&s.id, "test", late).await.is_err());
    // The swap ends here (cancelled, rolled back): the queued message runs
    // by itself once admission reopens.
    s.app.reopen_handoff(epoch).unwrap();
    until("the queued message to run", || {
        requests.lock().unwrap().len() == 1
    })
    .await;
}

// A background shell job is waited for, and never cancelled. Its end notice,
// which no turn can take while the daemon drains, is kept for the next one.
#[tokio::test]
async fn a_background_job_is_waited_for_not_cancelled() {
    use rb_tools::jobs::StartJob;
    let dir = rb_testing::TestDir::new();
    let cfg = crate::testing::fake_config_in(&dir, &[]);
    let (provider, _) = crate::testing::FnProvider::new(|_, _| crate::testing::text("done"));
    let s = crate::testing::test_session(cfg, provider, "dangerous", "").await;
    let app = s.app.clone();
    // As an opened session has: a journal for its notes.
    app.inject_queue(&s.id)
        .open_journal(dir.join("notes.json"))
        .unwrap();
    // A lead run's job tools start the pump that delivers a job's end.
    let _ = app.jobs_handle(dir.join("jobs"));
    let exec = rb_tools::exec::Exec::local();
    let release = dir.join("release");
    let command = format!(
        "while test ! -f '{}'; do sleep 0.01; done; printf done",
        release.display()
    );
    let job = app
        .jobs
        .start(StartJob {
            exec: &exec,
            session_id: &s.id,
            command: &command,
            cwd: &dir,
            log_dir: &dir.join("jobs"),
        })
        .await
        .unwrap();
    let epoch = app.begin_swap().unwrap();
    let seen = Arc::new(StdMutex::new(Vec::new()));
    let drain = {
        let seen = seen.clone();
        app.drain_swap(epoch, Duration::from_secs(30), move |wait, _| {
            seen.lock().unwrap().push(wait);
        })
    };
    tokio::pin!(drain);
    assert!(
        tokio::time::timeout(Duration::from_millis(300), &mut drain)
            .await
            .is_err(),
        "the drain waits for the job"
    );
    assert!(app.jobs.any_running(), "the drain does not cancel the job");
    let first = seen.lock().unwrap()[0].clone();
    assert!(
        first
            .iter()
            .any(|item| item.kind == WaitKind::Job && item.title == command),
        "{first:?} names job {}",
        job.id
    );
    std::fs::write(release, "release").unwrap();
    tokio::time::timeout(Duration::from_secs(10), &mut drain)
        .await
        .unwrap_or_else(|_| {
            panic!(
                "the drain ends with the job: {:?}",
                seen.lock().unwrap().last()
            )
        })
        .unwrap();
    let owed = app.inject_queue(&s.id).take();
    assert!(
        format!("{owed:?}").contains("done"),
        "the end notice is kept: {owed:?}"
    );
    app.reopen_handoff(epoch).unwrap();
    app.shutdown_jobs().await;
}

// The drain waits on what a session runs besides its turn: a background
// agent, a team member with a child running, an armed monitor. A team that
// runs nothing is not waited for. The owner stops each one, and the drain
// ends: it never wedges the daemon.
#[tokio::test]
async fn a_drain_waits_on_agents_team_members_and_monitors_until_they_stop() {
    let dir = rb_testing::TestDir::new();
    let cfg = crate::testing::fake_config_in(&dir, &[]);
    let (provider, _) = crate::testing::FnProvider::new(|_, _| crate::testing::text("ok"));
    let s = crate::testing::test_session(cfg, provider, "dangerous", "").await;
    let app = s.app.clone();
    let id = s.id.clone();
    app.spawns.register(
        "run-1",
        &id,
        &id,
        "explore",
        "map the repo",
        true,
        CancellationToken::new(),
        Default::default(),
    );
    {
        let mut teams = app.team_runtime.teams.write().await;
        for (team, name) in [("team-1", "busy team"), ("team-2", "idle team")] {
            teams
                .create(crate::teams::RuntimeTeam {
                    id: team.into(),
                    name: name.into(),
                    session_id: id.clone(),
                    lead: None,
                    members: [(
                        "scout".to_string(),
                        crate::teams::RuntimeTeamMember {
                            name: "scout".into(),
                            agent: "scout".into(),
                            status: crate::teams::TeamMemberStatus::Idle,
                        },
                    )]
                    .into_iter()
                    .collect(),
                    policy: rb_agent::agents::TeamPolicy::default(),
                })
                .unwrap();
        }
        teams
            .mark_running("team-1", "scout", "child-1".into())
            .unwrap();
    }
    app.monitors
        .insert_for_test(crate::jobs::Monitor {
            id: "mon-1".into(),
            parent_session_id: id.clone(),
            config: crate::jobs::MonitorConfig {
                command: "watch the build".into(),
                cwd: s.work.clone(),
                every: Duration::from_secs(60),
                timeout: Duration::from_secs(600),
                check_timeout: Duration::from_secs(10),
                success: crate::jobs::MonitorPredicate {
                    exit_code: Some(0),
                    output_contains: None,
                },
                failure: None,
            },
            cancel: CancellationToken::new(),
            handle: tokio::sync::Mutex::new(None),
            status: tokio::sync::Mutex::new(rb_ipc::MonitorStatus::Armed),
        })
        .await;
    let epoch = app.begin_swap().unwrap();
    let seen = Arc::new(StdMutex::new(Vec::new()));
    let drain = {
        let seen = seen.clone();
        app.drain_swap(epoch, Duration::from_secs(30), move |wait, _| {
            seen.lock().unwrap().push(wait);
        })
    };
    tokio::pin!(drain);
    assert!(
        tokio::time::timeout(Duration::from_millis(300), &mut drain)
            .await
            .is_err(),
        "the drain waits"
    );
    let wait = seen.lock().unwrap()[0].clone();
    let titles: Vec<(WaitKind, String)> = wait
        .iter()
        .map(|item| (item.kind, item.title.clone()))
        .collect();
    assert!(
        titles.contains(&(WaitKind::Child, "background agent run-1".into())),
        "{titles:?}"
    );
    assert!(
        titles.contains(&(WaitKind::Child, "team busy team: scout".into())),
        "{titles:?}"
    );
    assert!(
        titles.contains(&(WaitKind::Monitor, "watch the build".into())),
        "{titles:?}"
    );
    assert!(
        !titles.iter().any(|(_, title)| title.contains("idle team")),
        "{titles:?}"
    );
    // The owner stops each one.
    app.spawns.finish(
        "run-1",
        rb_schema::transcript::AgentNoticeStatus::Completed,
        "done".into(),
        None,
        None,
        Default::default(),
    );
    app.team_runtime
        .teams
        .write()
        .await
        .mark_completed("team-1", "scout", true)
        .unwrap();
    app.cancel_monitor(&id, "mon-1").await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), &mut drain)
        .await
        .expect("the drain ends once nothing runs")
        .unwrap();
    app.reopen_handoff(epoch).unwrap();
}

// Dropping the drain (the owner cancelled) reopens the same engine.
#[tokio::test]
async fn a_dropped_drain_reopens_the_engine() {
    let dir = rb_testing::TestDir::new();
    let cfg = crate::testing::fake_config_in(&dir, &[]);
    let app = Engine::builder(cfg.paths, cfg.settings).build().unwrap();
    let held = app.admit_operation().unwrap();
    let epoch = app.begin_swap().unwrap();
    assert!(
        tokio::time::timeout(
            Duration::from_millis(100),
            app.drain_swap(epoch, Duration::from_secs(30), |_, _| {})
        )
        .await
        .is_err()
    );
    assert!(app.admit_mutation().is_ok(), "the cancelled drain reopened");
    drop(held);
}

#[tokio::test]
async fn durable_flush_failure_reopens_the_old_engine() {
    let dir = rb_testing::TestDir::new();
    let cfg = crate::testing::fake_config_in(&dir, &[]);
    let app = Engine::builder(cfg.paths, cfg.settings).build().unwrap();
    app.store.ensure_dirs().await.unwrap();
    let index = app
        .store
        .sessions_dir()
        .join(rb_agent::session::index::INDEX_FILE);
    std::fs::create_dir(&index).unwrap();
    let epoch = app.begin_swap().unwrap();
    assert!(
        app.drain_swap(epoch, Duration::from_secs(30), |_, _| {})
            .await
            .is_err()
    );
    assert!(app.admit_operation().is_ok());
    std::fs::remove_dir(index).unwrap();
}

// A call parked on a swap gets its result in place and its turn goes on:
// to the provider it is an ordinary request with a tool result.
#[tokio::test]
async fn a_parked_call_is_answered_and_its_turn_continues() {
    let dir = rb_testing::TestDir::new();
    let cfg = crate::testing::fake_config_in(&dir, &[]);
    let (provider, requests) =
        crate::testing::FnProvider::new(|_, _| crate::testing::text("continuing"));
    let s = crate::testing::test_session(cfg, provider, "dangerous", "").await;
    {
        let mut session = s.handle.lock().await;
        session
            .messages
            .push(TranscriptMessage::user_text("reload yourself"));
        session.messages.push(TranscriptMessage::new(
            Role::Assistant,
            vec![ContentBlock::ToolUse {
                id: "reload-1".into(),
                name: "selfdev_reload".into(),
                input: serde_json::json!({"binary": "target/debug/rustbucket"}),
                preview: None,
            }],
        ));
        session.messages.push(TranscriptMessage::new(Role::Tool, vec![ContentBlock::ToolResult {
            tool_use_id: "reload-1".into(), output: "in progress".into(),
            is_error: false, tool_name: Some("selfdev_reload".into()), input: None,
            display: Some(serde_json::json!({"source":"rustbucket", "kind":"selfdev_reload", "phase":"parked", "generation":3, "target_sha256":"x"})),
            modified_by: Vec::new(), cleared_at: None, images: Vec::new(),
        }]));
        session.parked = Some(rb_schema::session::ParkedCall {
            call_id: "reload-1".into(),
            since: 1,
            generation: None,
        });
        s.app.log.save_durable(&session).await.unwrap();
    }
    let continued = s
        .app
        .finish_parked(&crate::ParkedOutcome::new(
            "Reload complete. The daemon now runs 0.1.0+next.",
            false,
        ))
        .await
        .unwrap();
    assert_eq!(continued, 1);
    until("the continuation's request", || {
        requests.lock().unwrap().len() == 1
    })
    .await;
    let request = format!("{:?}", requests.lock().unwrap()[0]);
    assert!(request.contains("Reload complete"), "{request}");
    assert!(!request.contains("in progress"), "{request}");
    tokio::time::timeout(Duration::from_secs(10), async {
        while s.app.active_turns.lock().await.contains_key(&s.id) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let session = s.handle.lock().await;
    assert!(session.parked.is_none());
    let results = crate::testing::results_in(&session.messages, "reload-1");
    assert_eq!(
        results,
        vec![(
            "Reload complete. The daemon now runs 0.1.0+next.".to_string(),
            false
        )]
    );
}

/// Leave `s` parked on a `selfdev_reload` call, as its turn does.
async fn park(s: &crate::testing::TestSession) {
    let mut session = s.handle.lock().await;
    session
        .messages
        .push(TranscriptMessage::user_text("reload yourself"));
    session.messages.push(TranscriptMessage::new(
        Role::Assistant,
        vec![ContentBlock::ToolUse {
            id: "reload-1".into(),
            name: "selfdev_reload".into(),
            input: serde_json::json!({"binary": "target/debug/rustbucket"}),
            preview: None,
        }],
    ));
    session.messages.push(TranscriptMessage::new(
        Role::Tool,
        vec![ContentBlock::ToolResult {
            tool_use_id: "reload-1".into(),
            output: "in progress".into(),
            is_error: false,
            tool_name: Some("selfdev_reload".into()),
            input: None,
            display: Some(serde_json::json!({"source":"rustbucket", "kind":"selfdev_reload", "phase":"parked", "generation":3})),
            modified_by: Vec::new(),
            cleared_at: None,
            images: Vec::new(),
        }],
    ));
    session.parked = Some(rb_schema::session::ParkedCall {
        call_id: "reload-1".into(),
        since: 1,
        generation: Some(3),
    });
    s.app.log.save_durable(&session).await.unwrap();
}

// A daemon that starts the ordinary way (no swap started it) finds a call
// parked by the daemon before it: it is told the reload did not happen, and
// no turn starts by itself. The session is no longer stuck.
#[tokio::test]
async fn a_call_parked_before_a_restart_is_told_the_reload_did_not_happen() {
    let dir = rb_testing::TestDir::new();
    let cfg = crate::testing::fake_config_in(&dir, &[]);
    let (provider, requests) = crate::testing::FnProvider::new(|_, _| crate::testing::text("ok"));
    let s = crate::testing::test_session(cfg, provider, "dangerous", "").await;
    park(&s).await;
    // The journal names another swap: nothing is known of this one.
    let other = crate::ParkedOutcome::new("Reload complete.", false).of(4);
    assert_eq!(s.app.settle_stale_parks(Some(&other)).await.unwrap(), 1);
    let session = s.handle.lock().await.clone();
    assert!(session.parked.is_none());
    let results = crate::testing::results_in(&session.messages, "reload-1");
    assert_eq!(results.len(), 1);
    assert!(
        results[0].0.contains("Reload did not happen") && results[0].1,
        "{results:?}"
    );
    assert!(requests.lock().unwrap().is_empty(), "no turn started");
}

// A daemon that crashed after it committed a swap, before it answered the
// calls parked on it, did move: at its next ordinary start those calls get
// the swap's outcome from the journal, not "did not happen".
#[tokio::test]
async fn a_call_parked_on_a_swap_that_committed_gets_its_outcome_at_start() {
    let dir = rb_testing::TestDir::new();
    let cfg = crate::testing::fake_config_in(&dir, &[]);
    let (provider, requests) = crate::testing::FnProvider::new(|_, _| crate::testing::text("ok"));
    let s = crate::testing::test_session(cfg, provider, "dangerous", "").await;
    park(&s).await;
    let known =
        crate::ParkedOutcome::new("Reload complete. The daemon now runs 0.1.0+next.", false).of(3);
    assert_eq!(s.app.settle_stale_parks(Some(&known)).await.unwrap(), 1);
    let session = s.handle.lock().await.clone();
    assert!(session.parked.is_none());
    let results = crate::testing::results_in(&session.messages, "reload-1");
    assert_eq!(
        results,
        vec![(
            "Reload complete. The daemon now runs 0.1.0+next.".to_string(),
            false
        )]
    );
    assert!(requests.lock().unwrap().is_empty(), "no turn started");
}

// Only the outcome of the swap a call parked on answers it.
#[tokio::test]
async fn another_swaps_outcome_does_not_answer_a_park() {
    let dir = rb_testing::TestDir::new();
    let cfg = crate::testing::fake_config_in(&dir, &[]);
    let (provider, _) = crate::testing::FnProvider::new(|_, _| crate::testing::text("ok"));
    let s = crate::testing::test_session(cfg, provider, "dangerous", "").await;
    park(&s).await;
    let other = crate::ParkedOutcome::new("Reload complete.", false).of(4);
    assert_eq!(s.app.finish_parked(&other).await.unwrap(), 0);
    assert!(s.handle.lock().await.parked.is_some());
}

// The swap ended (cancelled here) before the call's turn recorded its park:
// the turn that stops on the park is answered with that outcome and goes on.
#[tokio::test]
async fn a_call_that_parks_after_its_swap_ended_gets_the_outcome() {
    let dir = rb_testing::TestDir::new();
    let cfg = crate::testing::fake_config_in(&dir, &[]);
    let (provider, requests) = crate::testing::FnProvider::new(|_, _| crate::testing::text("ok"));
    let s = crate::testing::test_session(cfg, provider, "dangerous", "").await;
    s.app.expect_parked_outcome(3);
    // Swap 3 ended: nothing was parked yet.
    let cancelled =
        crate::ParkedOutcome::new("Reload cancelled: the owner stopped waiting.", true).of(3);
    assert_eq!(s.app.finish_parked(&cancelled).await.unwrap(), 0);
    park(&s).await;
    // A turn of the parked session stops at the park, and the park is
    // answered then.
    let submission = crate::turns::Submission {
        content: "are you back?".into(),
        mentions: vec![],
        images: vec![],
        delivery: rb_ipc::Delivery::Queue,
        client_msg_id: "one".into(),
    };
    s.app.submit_input(&s.id, "test", submission).await.unwrap();
    until("the continued turn's request", || {
        !requests.lock().unwrap().is_empty()
    })
    .await;
    let request = format!("{:?}", requests.lock().unwrap()[0]);
    assert!(request.contains("Reload cancelled"), "{request}");
    assert!(s.handle.lock().await.parked.is_none());
}

// Regression: SIGTERM saved sessions while their turns kept running tools,
// until SIGKILL cut the agent off mid-step 5 s later.
#[tokio::test]
async fn shutdown_stops_a_running_turn_between_tools() {
    let dir = rb_testing::TestDir::new();
    let cfg = crate::testing::fake_config_in(&dir, &[]);
    let (provider, requests) = crate::testing::FnProvider::new(|n, _| {
        if n == 0 {
            crate::testing::tool_calls(&[(
                "slow",
                "shell",
                serde_json::json!({"command": "touch started; while [ ! -f gate ]; do sleep 0.01; done; echo finished"}),
            )])
        } else {
            crate::testing::text("a request after shutdown began")
        }
    });
    let s = crate::testing::test_session(cfg, provider, "dangerous", "").await;
    let app = s.app.clone();
    let started = s.work.join("started");
    let gate = s.work.join("gate");
    let turn = running_turn(s, CancellationToken::new()).await;
    until("the tool to start", || started.exists()).await;
    // The stop is asked while the tool runs; the tool then finishes.
    let stop = tokio::spawn({
        let app = app.clone();
        async move {
            app.stop_turns_for_shutdown(Duration::from_secs(10), Duration::from_secs(1))
                .await
        }
    });
    until("the stop to be asked", || {
        app.lifecycle
            .boundary_stop
            .load(std::sync::atomic::Ordering::Acquire)
    })
    .await;
    std::fs::write(&gate, "").unwrap();
    stop.await.unwrap();
    let s = tokio::time::timeout(Duration::from_secs(1), turn)
        .await
        .expect("the turn ended at its boundary")
        .unwrap();
    assert_eq!(
        requests.lock().unwrap().len(),
        1,
        "no request after the stop"
    );
    let session = s.handle.lock().await.clone();
    let results = crate::testing::results_in(&session.messages, "slow");
    assert_eq!(results.len(), 1);
    assert!(
        results[0].0.contains("finished") && !results[0].1,
        "{results:?}"
    );
}

#[tokio::test]
async fn shutdown_cancels_a_turn_that_misses_its_grace() {
    let dir = rb_testing::TestDir::new();
    let cfg = crate::testing::fake_config_in(&dir, &[]);
    let (provider, _requests) = crate::testing::FnProvider::new(|_, _| {
        crate::testing::tool_calls(&[(
            "stuck",
            "shell",
            serde_json::json!({"command": "touch started; sleep 30"}),
        )])
    });
    let s = crate::testing::test_session(cfg, provider, "dangerous", "").await;
    let app = s.app.clone();
    let started = s.work.join("started");
    let cancel = CancellationToken::new();
    let turn = running_turn(s, cancel.clone()).await;
    until("the tool to start", || started.exists()).await;
    app.stop_turns_for_shutdown(Duration::from_millis(200), Duration::from_secs(3))
        .await;
    assert!(cancel.is_cancelled());
    assert!(app.active_turns.lock().await.is_empty());
    tokio::time::timeout(rb_testing::HANG_LIMIT, turn)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn dropping_an_admitted_future_releases_the_counter() {
    let lifecycle = Arc::new(Lifecycle::default());
    let operation = lifecycle.admit().unwrap();
    let task = tokio::spawn(async move {
        let _operation = operation;
        std::future::pending::<()>().await;
    });
    let epoch = lifecycle.begin().unwrap();
    lifecycle.close(epoch).unwrap();
    task.abort();
    let _ = task.await;
    tokio::time::timeout(Duration::from_secs(1), lifecycle.quiet(epoch))
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn claimed_command_slot_is_counted_until_release() {
    let dir = rb_testing::TestDir::new();
    let cfg = crate::testing::fake_config_in(&dir, &[]);
    let app = Arc::new(Engine::builder(cfg.paths, cfg.settings).build().unwrap());
    let runner = TurnRunner::new(app.clone());
    runner.claim_checked("held").await.unwrap().unwrap();
    let epoch = app.begin_swap().unwrap();
    assert_eq!(
        runner.claim_checked("new").await.unwrap_err(),
        AdmissionError::HandoffInProgress
    );
    assert!(!app.clone().try_drain_input("held").await);
    let drain = app.drain_swap(epoch, Duration::from_secs(30), |_, _| {});
    tokio::pin!(drain);
    assert!(
        tokio::time::timeout(Duration::from_millis(200), &mut drain)
            .await
            .is_err(),
        "a claimed slot holds the drain"
    );
    runner.release("held").await;
    tokio::time::timeout(Duration::from_secs(10), &mut drain)
        .await
        .unwrap()
        .unwrap();
    app.abort_handoff();
    assert!(runner.claim_checked("held").await.unwrap().is_some());
    runner.release("held").await;
}

/// A swap carries the unlock of a session the launch unlocked: the parked
/// `selfdev_reload` call of a `dangerous` session continues in `dangerous`,
/// not in the default mode, when the new daemon opens it. A session the
/// list does not call unlocked falls back as before.
#[tokio::test]
async fn a_swap_carries_the_launch_unlock_to_the_session_it_continues() {
    for unlocked in [true, false] {
        let dir = rb_testing::TestDir::new();
        let cfg = crate::testing::fake_config_in(&dir, &["anthropic"]);
        let (provider, _) = crate::testing::FnProvider::new(|_, _| crate::testing::text("ok"));
        let s = crate::testing::test_session(cfg, provider, "dangerous", "").await;
        park(&s).await;
        s.app
            .store
            .set_permission_mode(&s.id, "dangerous")
            .await
            .unwrap();
        // The old daemon names its live sessions at the checkpoint.
        s.app.write_handoff_live_sessions().await.unwrap();
        let list = dir.path().join("handoff/unlocked-sessions.json");
        let written: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&list).unwrap()).unwrap();
        assert_eq!(written, serde_json::json!([s.id]));
        if !unlocked {
            std::fs::write(&list, "[]").unwrap();
        }

        // The new daemon: the session is not open in it.
        s.app.close_session(&s.id).await.unwrap();
        s.app.record_handoff_continuation(1, None).await.unwrap();
        let continued = s
            .app
            .finish_parked(&crate::ParkedOutcome::new("Reload complete.", false))
            .await
            .unwrap();
        assert_eq!(continued, 1);
        let runtime = s.app.get_runtime(&s.id).await.unwrap();
        assert_eq!(runtime.engine.has_mode("dangerous"), unlocked);
        assert_eq!(
            runtime.current_mode().await,
            if unlocked { "dangerous" } else { "regular" }
        );
        until("the continued turn ends", || {
            s.app
                .active_turns
                .try_lock()
                .is_ok_and(|turns| !turns.contains_key(&s.id))
        })
        .await;
    }
}

/// A saved `dangerous` session and an engine over its data dir, for the
/// tests of what a handoff's unlock list does.
async fn saved_dangerous_session(
    dir: &rb_testing::TestDir,
) -> (Arc<crate::Engine>, String, String) {
    let cfg = crate::testing::fake_config_in(dir, &["anthropic"]);
    let app = Arc::new(crate::testing::build_engine(cfg).unwrap());
    let cwd = dir.to_string_lossy().into_owned();
    let mut record = rb_agent::session::SessionRecord::new("anthropic", "claude-sonnet-4-5", &cwd);
    record.messages.push(TranscriptMessage::user_text("hello"));
    app.store.save(&record).await.unwrap();
    app.store
        .set_permission_mode(&record.id, "dangerous")
        .await
        .unwrap();
    (app, record.id, cwd)
}

async fn open_mode(
    app: &Arc<crate::Engine>,
    id: &str,
    cwd: &str,
    from_daemon_process: bool,
) -> (String, bool) {
    app.open_session_with(
        Some(id.to_string()),
        "anthropic".into(),
        "claude-sonnet-4-5".into(),
        cwd.into(),
        crate::OpenOptions {
            from_daemon_process,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let runtime = app.get_runtime(id).await.unwrap();
    let answer = (
        runtime.current_mode().await,
        runtime.engine.has_mode("dangerous"),
    );
    app.close_session(id).await.unwrap();
    answer
}

fn write_unlocked(dir: &rb_testing::TestDir, ids: &[&str]) -> std::path::PathBuf {
    let path = dir.path().join("handoff/unlocked-sessions.json");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, serde_json::to_vec(ids).unwrap()).unwrap();
    path
}

// A process the daemon started neither uses nor consumes the unlock the
// swap left: the owner's open still gets it.
#[tokio::test]
async fn a_tools_open_after_a_swap_neither_uses_nor_consumes_the_unlock() {
    let dir = rb_testing::TestDir::new();
    let (app, id, cwd) = saved_dangerous_session(&dir).await;
    write_unlocked(&dir, &[&id]);
    app.record_handoff_continuation(1, None).await.unwrap();

    assert_eq!(
        open_mode(&app, &id, &cwd, true).await,
        ("regular".to_string(), false)
    );
    assert_eq!(
        open_mode(&app, &id, &cwd, false).await,
        ("dangerous".to_string(), true)
    );
    // Once: the entry went with the first open that took it.
    assert_eq!(
        open_mode(&app, &id, &cwd, false).await,
        ("regular".to_string(), false)
    );
}

// The unlock is for the owner who comes back soon: past the window an open
// without the flag is locked.
#[tokio::test]
async fn the_unlock_a_swap_left_expires() {
    let dir = rb_testing::TestDir::new();
    let (app, id, cwd) = saved_dangerous_session(&dir).await;
    app.sessions
        .hold_handoff_unlocks([id.clone()], Duration::ZERO);
    assert_eq!(
        open_mode(&app, &id, &cwd, false).await,
        ("regular".to_string(), false)
    );
    // A window that has not passed holds it.
    app.sessions
        .hold_handoff_unlocks([id.clone()], Duration::from_secs(60));
    assert_eq!(
        open_mode(&app, &id, &cwd, false).await,
        ("dangerous".to_string(), true)
    );
}

// A list left on disk, or planted, is not read by a start that finds its
// generation recorded already, and it is removed.
#[tokio::test]
async fn a_leftover_unlock_list_is_never_held_and_is_removed() {
    let dir = rb_testing::TestDir::new();
    let (app, id, cwd) = saved_dangerous_session(&dir).await;
    app.record_handoff_continuation(5, None).await.unwrap();
    let list = write_unlocked(&dir, &[&id]);
    for generation in [5, 3] {
        app.record_handoff_continuation(generation, None)
            .await
            .unwrap();
        assert!(!list.exists(), "generation {generation}");
        write_unlocked(&dir, &[&id]);
    }
    app.record_handoff_continuation(5, None).await.unwrap();
    assert_eq!(
        open_mode(&app, &id, &cwd, false).await,
        ("regular".to_string(), false)
    );
}
