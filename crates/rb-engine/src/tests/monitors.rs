//! Monitors: arming, listing, cancelling, waking a session, and their
//! processes.

use super::*;

/// Build a live session with a permission runtime in `mode`, a bus, and the
/// echo provider installed — enough for the monitor timer + wake path to run.
async fn live_monitor_session(app: &Arc<Engine>, mode: &str) -> String {
    let s = SessionRecord::new("anthropic", "claude-sonnet-4-5", "/tmp");
    let id = s.id.clone();
    app.insert_session_for_test(s).await;
    install_test_runtime(app, &id).await;
    app.get_runtime(&id)
        .await
        .unwrap()
        .set_mode(mode.to_string())
        .await;
    app.insert_bus_for_test(&id, Arc::new(SessionBus::new(&id)))
        .await;
    id
}

fn monitor_call(session_id: &str, input: serde_json::Value) -> MonitorCall {
    MonitorCall {
        session_id: session_id.to_string(),
        cwd: scratch_dir(),
        input,
    }
}

async fn transcript_has_monitor_notice(app: &Arc<Engine>, id: &str) -> bool {
    let s = app.get_session(id).await.unwrap();
    let g = s.lock().await;
    g.messages
        .iter()
        .flat_map(|m| m.content.iter())
        .any(|b| matches!(b, ContentBlock::Reminder { kind, .. } if kind == "monitor"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn monitor_register_arms_lists_and_cancels() {
    let app = Arc::new(build_engine(fake_config()).expect("build_engine"));
    let id = live_monitor_session(&app, "dangerous").await;

    // Success predicate never matches, so it stays armed for the test window.
    let armed = app
        .clone()
        .monitor_register(monitor_call(
            &id,
            serde_json::json!({
                "command": "true",
                "success": { "output_contains": "NEVERMATCH" }
            }),
        ))
        .await
        .expect("register");
    assert_eq!(armed["status"], "armed");
    let monitor_id = armed["monitor_id"].as_str().unwrap().to_string();

    let listed = app
        .clone()
        .monitor_list(monitor_call(&id, serde_json::json!({})))
        .await
        .expect("list");
    let monitors = listed["monitors"].as_array().unwrap();
    assert_eq!(monitors.len(), 1);
    assert_eq!(monitors[0]["monitor_id"], monitor_id);

    let cancelled = app
        .clone()
        .monitor_cancel(monitor_call(&id, serde_json::json!({ "id": monitor_id })))
        .await
        .expect("cancel");
    assert_eq!(cancelled["status"], "cancelled");

    // Gone from the live list after cancel.
    let after = app
        .clone()
        .monitor_list(monitor_call(&id, serde_json::json!({})))
        .await
        .expect("list");
    assert!(after["monitors"].as_array().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn monitor_register_rejects_invalid_input() {
    let app = Arc::new(build_engine(fake_config()).expect("build_engine"));
    let id = live_monitor_session(&app, "dangerous").await;

    let no_command = app
        .clone()
        .monitor_register(monitor_call(
            &id,
            serde_json::json!({ "success": { "exit_code": 0 } }),
        ))
        .await;
    assert!(no_command.is_err(), "missing command must error");

    let no_success = app
        .clone()
        .monitor_register(monitor_call(&id, serde_json::json!({ "command": "true" })))
        .await;
    assert!(no_success.is_err(), "missing success predicate must error");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn monitor_cancel_unknown_id_errors() {
    let app = Arc::new(build_engine(fake_config()).expect("build_engine"));
    let id = live_monitor_session(&app, "dangerous").await;
    let err = app
        .clone()
        .monitor_cancel(monitor_call(
            &id,
            serde_json::json!({ "id": "does-not-exist" }),
        ))
        .await;
    assert!(err.is_err(), "unknown monitor id must error");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn monitor_register_denied_in_plan_mode_does_not_arm() {
    let app = Arc::new(build_engine(fake_config()).expect("build_engine"));
    // `false` is not a read-only command, so plan mode denies it.
    let id = live_monitor_session(&app, "plan").await;
    let result = app
        .clone()
        .monitor_register(monitor_call(
            &id,
            serde_json::json!({
                "command": "false",
                "success": { "exit_code": 0 }
            }),
        ))
        .await;
    assert!(result.is_err(), "a denied command must not arm");
    // Nothing was registered.
    let listed = app
        .clone()
        .monitor_list(monitor_call(&id, serde_json::json!({})))
        .await
        .expect("list");
    assert!(listed["monitors"].as_array().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn monitor_terminal_state_injects_exactly_one_wake_turn() {
    let app = Arc::new(build_engine(fake_config()).expect("build_engine"));
    install_echo_provider(&app).await;
    let id = live_monitor_session(&app, "dangerous").await;

    // `true` succeeds immediately (exit 0) on the first check.
    app.clone()
        .monitor_register(monitor_call(
            &id,
            serde_json::json!({
                "command": "true",
                "success": { "exit_code": 0 }
            }),
        ))
        .await
        .expect("register");

    // Poll for the wake continuation to land in the transcript.
    let mut woke = false;
    for _ in 0..200 {
        if transcript_has_monitor_notice(&app, &id).await {
            woke = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(woke, "a terminal monitor should inject a wake turn");

    // Exactly one monitor note, followed by the echo provider's assistant ack.
    let s = app.get_session(&id).await.unwrap();
    let g = s.lock().await;
    let notices = g
        .messages
        .iter()
        .flat_map(|m| m.content.iter())
        .filter(|b| matches!(b, ContentBlock::Reminder { kind, .. } if kind == "monitor"))
        .count();
    assert_eq!(notices, 1, "exactly one wake per monitor");
    let untrusted = g.messages.iter().flat_map(|m| m.content.iter()).any(
        |b| matches!(b, ContentBlock::Reminder { kind, untrusted: true, .. } if kind == "monitor"),
    );
    assert!(untrusted, "a check's output is not the harness's");
    let assistant_ack = g.messages.iter().any(|m| {
        matches!(m.role, Role::Assistant)
            && m.content
                .iter()
                .any(|b| matches!(b, ContentBlock::Text { text } if text.contains("ack")))
    });
    assert!(assistant_ack, "the wake turn ran through the provider");
    // The record was persisted as terminal.
    assert!(
        g.monitors.iter().any(|m| m.status.is_terminal()),
        "a terminal record should be persisted"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn monitor_wake_is_deferred_while_a_turn_is_in_flight() {
    let app = Arc::new(build_engine(fake_config()).expect("build_engine"));
    install_echo_provider(&app).await;
    let id = live_monitor_session(&app, "dangerous").await;

    // Simulate a client turn already in flight for this session.
    let in_flight = CancellationToken::new();
    app.active_turns.lock().await.insert(id.clone(), in_flight);

    app.clone()
        .monitor_register(monitor_call(
            &id,
            serde_json::json!({
                "command": "true",
                "success": { "exit_code": 0 }
            }),
        ))
        .await
        .expect("register");

    // Give the monitor time to fire and enqueue its wake.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        !transcript_has_monitor_notice(&app, &id).await,
        "the wake must be deferred while a turn holds the slot"
    );

    // Free the slot and drain: the deferred wake now runs.
    app.active_turns.lock().await.remove(&id);
    app.clone().spawn_wake_drain(id.clone());

    let mut woke = false;
    for _ in 0..200 {
        if transcript_has_monitor_notice(&app, &id).await {
            woke = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(woke, "the deferred wake should run once the slot frees");
}

#[cfg(unix)]
fn pid_alive(pid: i32) -> bool {
    let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
    if rc == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn close_session_kills_monitor_check_process_group() {
    let app = Arc::new(build_engine(fake_config()).expect("build_engine"));
    let id = live_monitor_session(&app, "dangerous").await;

    let pidfile = scratch_dir().join("monitor-pgroup.pid");
    let pidfile_str = pidfile.to_str().unwrap().to_string();
    // The check records its own group-leader PID, then blocks. The success
    // predicate never matches, so the check is still running when we close.
    let command = format!("echo $$ > {pidfile_str}; sleep 30");
    app.clone()
        .monitor_register(monitor_call(
            &id,
            serde_json::json!({
                "command": command,
                "success": { "output_contains": "NEVERMATCH" }
            }),
        ))
        .await
        .expect("register");

    // Wait for the check to record its process-group leader PID.
    let mut pgid = None;
    for _ in 0..200 {
        if let Ok(contents) = std::fs::read_to_string(&pidfile)
            && let Ok(pid) = contents.trim().parse::<i32>()
        {
            pgid = Some(pid);
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let pgid = pgid.expect("check should have recorded its PID");

    // Closing the session must cancel the monitor and SIGKILL the check's
    // whole process group.
    app.close_session(&id).await.expect("close");

    let mut dead = false;
    for _ in 0..200 {
        if !pid_alive(pgid) {
            dead = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let _ = std::fs::remove_file(&pidfile);
    if !dead {
        unsafe {
            libc::kill(pgid as libc::pid_t, libc::SIGKILL);
        }
    }
    assert!(dead, "the check's process group must be killed on close");
}

// Regression: a monitor's checks ran through the engine's plain `Exec`, so in
// plan mode a monitor on `git status` ran the repository's fsmonitor and
// hooks, which the plan-mode shell call is guarded against.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plan_mode_monitor_runs_git_with_the_repository_programs_off() {
    let app = Arc::new(build_engine(fake_config()).expect("build_engine"));
    install_echo_provider(&app).await;
    let id = live_monitor_session(&app, "plan").await;

    // The guard points core.hooksPath at /dev/null; without it the check
    // prints the user's own setting or nothing, and the monitor times out.
    app.clone()
        .monitor_register(monitor_call(
            &id,
            serde_json::json!({
                "command": "git config --get core.hooksPath",
                "success": { "output_contains": "/dev/null" },
                "every_seconds": 5,
                "timeout_seconds": 5,
            }),
        ))
        .await
        .expect("a read-only git command arms in plan mode");

    let mut status = rb_schema::transcript::MonitorStatus::Armed;
    for _ in 0..400 {
        let s = app.get_session(&id).await.unwrap();
        if let Some(record) = s.lock().await.monitors.first()
            && record.status.is_terminal()
        {
            status = record.status;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(status, rb_schema::transcript::MonitorStatus::Succeeded);
}
