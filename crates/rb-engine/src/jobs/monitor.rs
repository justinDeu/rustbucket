use super::MonitorCall;
use super::{Monitor, MonitorConfig, MonitorPredicate};
use crate::Engine;
use anyhow::Result;
use anyhow::anyhow;
use rb_agent::session::MonitorRecord;
use rb_agent::session::SessionRecord;
use rb_ipc::MonitorStatus;
use rb_ipc::ServerEvent;
use rb_schema::transcript::ContentBlock;
use rb_schema::transcript::TranscriptMessage;
use rb_tools::Tool;
use rb_tools::exec::{ExecOutcome, ExecPurpose, shell_spec};
use rb_tools::limits::MAX_TIMEOUT_SECS;
use rb_tools::permissions::PermissionEffect;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

/// Poll interval defaults/bounds (issue #94).
const EVERY_DEFAULT_SECS: u64 = 30;
const EVERY_MIN_SECS: u64 = 5;
/// Total-deadline defaults/bounds.
const TOTAL_TIMEOUT_DEFAULT_SECS: u64 = 1800;
const TOTAL_TIMEOUT_CAP_SECS: u64 = 7200;
/// Per-check timeout default (further clamped by the shell `MAX_TIMEOUT_SECS`).
const CHECK_TIMEOUT_DEFAULT_SECS: u64 = 60;
/// Consecutive check errors (spawn failure / per-check timeout) that retire a
/// monitor as `Errored` rather than polling forever against a broken command.
const MAX_CONSECUTIVE_ERRORS: u32 = 3;

impl Engine {
    /// Register a periodic monitor for a session. Evaluates the command through
    /// the session's permission engine at register time: `Allow` arms it;
    /// `Deny`/`Ask` refuse with an actionable error (never silently arm). On
    /// success, spawns the timer task and returns the monitor id + armed
    /// notice.
    pub async fn monitor_register(self: Arc<Self>, call: MonitorCall) -> Result<serde_json::Value> {
        let config = parse_monitor_config(&call.input, &call.cwd).map_err(|e| anyhow!(e))?;

        match self
            .monitor_permission_effect(&call.session_id, &config)
            .await?
        {
            PermissionEffect::Allow => {}
            PermissionEffect::Deny => {
                return Err(anyhow!(
                    "monitor not armed: the command `{}` is denied by the current permission \
                     mode. Adjust the mode or the command, then register again.",
                    config.command
                ));
            }
            PermissionEffect::Ask | PermissionEffect::Pass => {
                return Err(anyhow!(
                    "monitor not armed: the command `{}` needs approval in the current \
                     permission mode, and a background monitor cannot prompt. Approve it once \
                     by running it via the shell tool (choose \"allow for session\"), or switch \
                     to a mode that allows it, then register the monitor again.",
                    config.command
                ));
            }
        }

        let monitor_id = uuid::Uuid::new_v4().to_string();
        let cancel = CancellationToken::new();

        let app = self.clone();
        let task_id = monitor_id.clone();
        let task_session = call.session_id.clone();
        let task_config = config.clone();
        let task_cancel = cancel.clone();
        let handle = tokio::spawn(async move {
            run_monitor(app, task_id, task_session, task_config, task_cancel).await;
        });

        self.monitors.map.write().await.insert(
            monitor_id.clone(),
            Monitor {
                id: monitor_id.clone(),
                parent_session_id: call.session_id.clone(),
                config: config.clone(),
                cancel,
                handle: Mutex::new(Some(handle)),
                status: Mutex::new(MonitorStatus::Armed),
            },
        );

        // Transient user-visible ack (does not touch the session lock the loop
        // is holding for this turn).
        if let Some(bus) = self.get_bus(&call.session_id).await {
            bus.send(ServerEvent::Info {
                message: format!(
                    "monitor {monitor_id} armed: `{}` every {}s (deadline {}s)",
                    config.command,
                    config.every.as_secs(),
                    config.timeout.as_secs()
                ),
            });
        }

        Ok(serde_json::json!({
            "monitor_id": monitor_id,
            "status": "armed",
            "command": config.command,
            "every_seconds": config.every.as_secs(),
            "timeout_seconds": config.timeout.as_secs(),
        }))
    }

    /// Cancel a monitor owned by this session. Idempotent: cancelling an
    /// already-terminal monitor returns its existing status. A fresh cancel
    /// stops the timer (SIGKILLing any in-flight check's process group) and
    /// records the outcome off the turn's session lock.
    /// A client's cancel of a monitor of `session_id` (`CancelMonitor`), as
    /// the model's `monitor_cancel` would.
    pub async fn cancel_monitor(
        self: &Arc<Self>,
        session_id: &str,
        monitor_id: &str,
    ) -> Result<serde_json::Value> {
        self.clone()
            .monitor_cancel(MonitorCall {
                session_id: session_id.to_string(),
                cwd: std::path::PathBuf::from("."),
                input: serde_json::json!({ "id": monitor_id }),
            })
            .await
    }

    pub async fn monitor_cancel(self: Arc<Self>, call: MonitorCall) -> Result<serde_json::Value> {
        let id = call
            .input
            .get("id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow!("monitor_cancel requires {{\"id\": \"...\"}}"))?
            .to_string();

        // Transition under the monitors lock; snapshot the command for the
        // record before we drop the entry.
        let outcome = {
            let monitors = self.monitors.map.read().await;
            let Some(monitor) = monitors.get(&id) else {
                return Err(anyhow!("unknown monitor id: {id}"));
            };
            if monitor.parent_session_id != call.session_id {
                return Err(anyhow!("unknown monitor id: {id}"));
            }
            let mut status = monitor.status.lock().await;
            if status.is_terminal() {
                (*status, monitor.config.command.clone(), false)
            } else {
                *status = MonitorStatus::Cancelled;
                monitor.cancel.cancel();
                (
                    MonitorStatus::Cancelled,
                    monitor.config.command.clone(),
                    true,
                )
            }
        };
        let (status, command, fresh) = outcome;

        if fresh {
            // Drop the live entry; the cancelled task self-terminates (it
            // killed its process group in the shell exec's cancel arm).
            self.monitors.map.write().await.remove(&id);
            // Persist + notice off the loop's session lock.
            self.clone().spawn_retire_persist(
                call.session_id.clone(),
                id.clone(),
                command.clone(),
                MonitorStatus::Cancelled,
                Some(format!("monitor `{command}` ({id}) cancelled.")),
            );
            if let Some(bus) = self.get_bus(&call.session_id).await {
                bus.send(ServerEvent::Info {
                    message: format!("monitor {id} cancelled"),
                });
            }
        }

        Ok(serde_json::json!({
            "monitor_id": id,
            "status": status.label(),
            "command": command,
        }))
    }

    /// List this session's monitors and their current status.
    pub async fn monitor_list(self: Arc<Self>, call: MonitorCall) -> Result<serde_json::Value> {
        let monitors = self.monitors.map.read().await;
        let mut list = Vec::new();
        for monitor in monitors
            .values()
            .filter(|m| m.parent_session_id == call.session_id)
        {
            let status = *monitor.status.lock().await;
            list.push(serde_json::json!({
                "monitor_id": monitor.id,
                "command": monitor.config.command,
                "status": status.label(),
                "every_seconds": monitor.config.every.as_secs(),
                "timeout_seconds": monitor.config.timeout.as_secs(),
            }));
        }
        Ok(serde_json::json!({ "monitors": list }))
    }

    /// Evaluate the monitor's command as a `shell` invocation through the
    /// session's permission engine. Used both at register time and on every
    /// tick so periodic checks never bypass the approved scope.
    async fn monitor_permission_effect(
        &self,
        session_id: &str,
        config: &MonitorConfig,
    ) -> Result<PermissionEffect> {
        let runtime = self
            .get_runtime(session_id)
            .await
            .ok_or_else(|| anyhow!("session has no permission runtime"))?;
        let mode = runtime.current_mode().await;
        let tool = rb_tools::shell::ShellTool::new();
        let args = serde_json::json!({ "command": config.command });
        // A monitor is judged on its whole command line, with no session
        // roots: no `cd` prefix re-roots what a monitor runs.
        let request = rb_tools::permissions::request::build_permission_request(
            session_id,
            &mode,
            tool.descriptor(),
            &args,
            &config.cwd,
            &rb_tools::scope::ScopeRoots::new(&config.cwd, &[], None),
        )?;
        Ok(runtime.engine.evaluate(request, &mode)?.effect)
    }

    /// Upsert a monitor's persisted record on the session and save. Acquires
    /// the session lock, so callers on the turn path must defer this (the loop
    /// holds that lock for the whole turn). No-op if the session is gone.
    async fn upsert_monitor_record(
        &self,
        session_id: &str,
        monitor_id: &str,
        command: &str,
        status: MonitorStatus,
        finished: bool,
    ) {
        let Some(handle) = self.get_session(session_id).await else {
            return;
        };
        let now = rb_agent::session::now_unix();
        let mut sess = handle.lock().await;
        if let Some(record) = sess.monitors.iter_mut().find(|r| r.id == monitor_id) {
            record.status = status;
            if finished {
                record.finished_at = Some(now);
            }
        } else {
            sess.monitors.push(MonitorRecord {
                id: monitor_id.to_string(),
                command: command.to_string(),
                status,
                created_at: now,
                finished_at: if finished { Some(now) } else { None },
            });
        }
        sess.touch();
        let _ = self.log.save(&sess).await;
    }

    /// Append a display-only `Role::System` notice to the transcript (persisted,
    /// filtered from provider requests) and broadcast it. Acquires the session
    /// lock; callers on the turn path must defer.
    async fn append_monitor_system_notice(&self, session_id: &str, text: String) {
        let Some(handle) = self.get_session(session_id).await else {
            return;
        };
        let message = TranscriptMessage::system_text(text);
        {
            let mut sess = handle.lock().await;
            sess.messages.push(message.clone());
            sess.touch();
            let _ = self.log.save(&sess).await;
            if let Some(runtime) = self.get_runtime(session_id).await {
                rb_agent::hooks::notify_added(runtime.hooks.as_ref(), &sess, &message).await;
            }
        }
        if let Some(bus) = self.get_bus(session_id).await {
            bus.send(ServerEvent::MessageAdded { message });
        }
    }

    /// Persist a terminal record and (optionally) append a system notice, off
    /// the turn's session lock. Used by cancel so the synthetic-tool dispatch
    /// (which runs while the loop holds the session lock) never blocks.
    fn spawn_retire_persist(
        self: Arc<Self>,
        session_id: String,
        monitor_id: String,
        command: String,
        status: MonitorStatus,
        notice: Option<String>,
    ) {
        tokio::spawn(async move {
            self.upsert_monitor_record(&session_id, &monitor_id, &command, status, true)
                .await;
            if let Some(text) = notice {
                self.append_monitor_system_notice(&session_id, text).await;
            }
        });
    }

    /// Finalize a monitor that reached a terminal state in its timer task:
    /// dedup against a concurrent cancel, persist the record, drop the live
    /// entry, and wake the session with a `MonitorNotice` continuation.
    #[allow(clippy::too_many_arguments)]
    async fn finalize_monitor(
        self: Arc<Self>,
        monitor_id: String,
        session_id: String,
        command: String,
        status: MonitorStatus,
        last_output: Option<String>,
        checks: u32,
        elapsed_seconds: u64,
    ) {
        // Dedup: a concurrent `monitor_cancel`/`close_session` may have already
        // set a terminal status. Only the writer that flips it from `Armed`
        // proceeds, so the session is woken at most once.
        {
            let monitors = self.monitors.map.read().await;
            let Some(monitor) = monitors.get(&monitor_id) else {
                return;
            };
            let mut current = monitor.status.lock().await;
            if current.is_terminal() {
                return;
            }
            *current = status;
        }

        self.upsert_monitor_record(&session_id, &monitor_id, &command, status, true)
            .await;
        self.monitors.map.write().await.remove(&monitor_id);

        let block = ContentBlock::MonitorNotice {
            id: monitor_id.clone(),
            command,
            status,
            last_output,
            checks,
            elapsed_seconds,
        };
        let Some(text) = rb_providers::model_text::monitor_notice(&block) else {
            return;
        };
        // The check's output is not the harness's to vouch for.
        let spec = rb_schema::hook::NoteSpec::new(
            format!("monitor.{}", super::shell::note_name(&monitor_id)),
            text,
        )
        .kind("monitor")
        .untrusted();
        self.queue_core_note(session_id, spec, true, None).await;
    }

    /// Cancel and await every monitor task (bounded), so the daemon does not
    /// leave orphaned check process groups behind on shutdown.
    pub async fn shutdown_monitors(&self) {
        let handles: Vec<Mutex<Option<tokio::task::JoinHandle<()>>>> = {
            let mut monitors = self.monitors.map.write().await;
            monitors
                .drain()
                .map(|(_, monitor)| {
                    monitor.cancel.cancel();
                    monitor.handle
                })
                .collect()
        };
        for slot in handles {
            if let Some(handle) = slot.lock().await.take() {
                let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
            }
        }
    }

    /// Tear down every monitor belonging to `session_id` (called from
    /// `close_session`). Cancels each timer — which SIGKILLs any in-flight
    /// check's process group and lets the detached task exit — and drops the
    /// live entries.
    pub(crate) async fn teardown_session_monitors(&self, session_id: &str) {
        let ids: Vec<String> = {
            let monitors = self.monitors.map.read().await;
            monitors
                .values()
                .filter(|m| m.parent_session_id == session_id)
                .map(|m| m.id.clone())
                .collect()
        };
        if ids.is_empty() {
            return;
        }
        let mut monitors = self.monitors.map.write().await;
        for id in ids {
            if let Some(monitor) = monitors.remove(&id) {
                monitor.cancel.cancel();
            }
        }
    }

    /// Retire monitor records that were still `armed` when the daemon last shut
    /// down (their in-memory timers did not survive the restart). Marks each
    /// `CancelledOnRestart`; returns the retired commands for a notice. Called
    /// from `open_session` on the just-loaded record.
    pub(crate) fn retire_stale_monitor_records(session: &mut SessionRecord) -> Vec<String> {
        let now = rb_agent::session::now_unix();
        let mut retired = Vec::new();
        for record in session.monitors.iter_mut() {
            if !record.status.is_terminal() {
                record.status = MonitorStatus::CancelledOnRestart;
                record.finished_at = Some(now);
                retired.push(record.command.clone());
            }
        }
        retired
    }
}

/// The monitor timer task: poll on a `tokio::time::interval`, run the check
/// inline (so checks never overlap), classify against the predicates, and
/// finalize on the first terminal condition.
async fn run_monitor(
    app: Arc<Engine>,
    monitor_id: String,
    session_id: String,
    config: MonitorConfig,
    cancel: CancellationToken,
) {
    // Persist the armed record (deferred if a turn holds the session lock).
    app.upsert_monitor_record(
        &session_id,
        &monitor_id,
        &config.command,
        MonitorStatus::Armed,
        false,
    )
    .await;

    let started = Instant::now();
    let mut ticker = tokio::time::interval(config.every);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut checks: u32 = 0;
    let mut consecutive_errors: u32 = 0;
    let mut last_output: Option<String> = None;

    let terminal = loop {
        tokio::select! {
            biased;
            () = cancel.cancelled() => return, // canceller owns status + teardown
            _ = ticker.tick() => {}
        }

        if started.elapsed() >= config.timeout {
            break MonitorStatus::TimedOut;
        }

        // Re-evaluate permission every tick — never bypass the approved scope.
        match app.monitor_permission_effect(&session_id, &config).await {
            Ok(PermissionEffect::Allow) => {}
            _ => break MonitorStatus::Errored,
        }
        // A check runs as a shell call in the session's current mode would:
        // in plan mode, git runs none of the repository's programs.
        let Some(runtime) = app.get_runtime(&session_id).await else {
            break MonitorStatus::Errored;
        };
        let exec = app.session_exec(&runtime).await;

        let check_secs = config.check_timeout.as_secs().max(1);
        let spec = shell_spec(&config.command, &config.cwd)
            .purpose(ExecPurpose::Monitor)
            .timeout(Duration::from_secs(check_secs));
        match exec.capture(spec, Some(&cancel)).await {
            Ok(ExecOutcome::Completed(capture)) => {
                checks += 1;
                consecutive_errors = 0;
                let exit = capture.exit.code();
                let combined = combine_output(&capture.stdout.text(), &capture.stderr.text());
                last_output = Some(combined.clone());
                if let Some(failure) = &config.failure
                    && failure.matches(exit, &combined)
                {
                    break MonitorStatus::Failed;
                }
                if config.success.matches(exit, &combined) {
                    break MonitorStatus::Succeeded;
                }
            }
            Ok(ExecOutcome::TimedOut(_)) => {
                consecutive_errors += 1;
                if consecutive_errors >= MAX_CONSECUTIVE_ERRORS {
                    break MonitorStatus::Errored;
                }
            }
            // The cancel token fired mid-check; the canceller owns teardown.
            Ok(ExecOutcome::Cancelled(_)) => return,
            Err(_) => {
                consecutive_errors += 1;
                if consecutive_errors >= MAX_CONSECUTIVE_ERRORS {
                    break MonitorStatus::Errored;
                }
            }
        }

        // A long check can cross the deadline; check again after it.
        if started.elapsed() >= config.timeout {
            break MonitorStatus::TimedOut;
        }
    };

    let elapsed = started.elapsed().as_secs();
    app.finalize_monitor(
        monitor_id,
        session_id,
        config.command.clone(),
        terminal,
        last_output,
        checks,
        elapsed,
    )
    .await;
}

/// Combine a check's rendered stdout and stderr into one string for predicate
/// matching (`output_contains` spans both streams).
fn combine_output(stdout: &str, stderr: &str) -> String {
    match (stdout.is_empty(), stderr.is_empty()) {
        (false, false) => format!("{stdout}\n{stderr}"),
        (false, true) => stdout.to_string(),
        (true, false) => stderr.to_string(),
        (true, true) => String::new(),
    }
}

/// Parse and clamp a `monitor_register` tool input into a [`MonitorConfig`].
/// Returns a human-readable error string (recorded as a tool error) on any
/// invalid input.
fn parse_monitor_config(
    input: &serde_json::Value,
    cwd: &Path,
) -> std::result::Result<MonitorConfig, String> {
    let command = input
        .get("command")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or("monitor_register requires a non-empty \"command\"")?
        .to_string();

    let every = input
        .get("every_seconds")
        .and_then(|v| v.as_u64())
        .unwrap_or(EVERY_DEFAULT_SECS)
        .max(EVERY_MIN_SECS);
    // Total deadline: clamped to the cap, and never below one poll interval.
    let timeout = input
        .get("timeout_seconds")
        .and_then(|v| v.as_u64())
        .unwrap_or(TOTAL_TIMEOUT_DEFAULT_SECS)
        .min(TOTAL_TIMEOUT_CAP_SECS)
        .max(every);
    let check_timeout = input
        .get("check_timeout_seconds")
        .and_then(|v| v.as_u64())
        .unwrap_or(CHECK_TIMEOUT_DEFAULT_SECS)
        .clamp(1, MAX_TIMEOUT_SECS);

    let success = parse_predicate(input.get("success"))
        .map_err(|e| format!("\"success\" {e}"))?
        .ok_or(
            "monitor_register requires a \"success\" predicate with an exit_code and/or \
             output_contains",
        )?;
    let failure = parse_predicate(input.get("failure")).map_err(|e| format!("\"failure\" {e}"))?;

    Ok(MonitorConfig {
        command,
        cwd: cwd.to_path_buf(),
        every: Duration::from_secs(every),
        timeout: Duration::from_secs(timeout),
        check_timeout: Duration::from_secs(check_timeout),
        success,
        failure,
    })
}

/// Parse one predicate object. `None` (or JSON null) yields `Ok(None)`. An
/// object with neither field set is an error — a predicate must constrain
/// something.
fn parse_predicate(
    value: Option<&serde_json::Value>,
) -> std::result::Result<Option<MonitorPredicate>, String> {
    let Some(value) = value else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    let obj = value.as_object().ok_or("must be an object")?;
    let exit_code = match obj.get("exit_code") {
        Some(v) if !v.is_null() => Some(v.as_i64().ok_or("exit_code must be an integer")? as i32),
        _ => None,
    };
    let output_contains = match obj.get("output_contains") {
        Some(v) if !v.is_null() => Some(
            v.as_str()
                .ok_or("output_contains must be a string")?
                .to_string(),
        ),
        _ => None,
    };
    if exit_code.is_none() && output_contains.is_none() {
        return Err("needs at least one of exit_code or output_contains".to_string());
    }
    Ok(Some(MonitorPredicate {
        exit_code,
        output_contains,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rb_agent::session::SessionRecord;
    use std::path::PathBuf;

    fn cwd() -> PathBuf {
        crate::testing::scratch_dir()
    }

    #[test]
    fn parse_defaults_and_clamps() {
        let config = parse_monitor_config(
            &serde_json::json!({ "command": "true", "success": { "exit_code": 0 } }),
            &cwd(),
        )
        .expect("parse");
        assert_eq!(config.every, Duration::from_secs(EVERY_DEFAULT_SECS));
        assert_eq!(
            config.timeout,
            Duration::from_secs(TOTAL_TIMEOUT_DEFAULT_SECS)
        );
        assert_eq!(
            config.check_timeout,
            Duration::from_secs(CHECK_TIMEOUT_DEFAULT_SECS)
        );
        assert!(config.failure.is_none());
    }

    #[test]
    fn parse_clamps_bounds() {
        let config = parse_monitor_config(
            &serde_json::json!({
                "command": "true",
                "every_seconds": 1,          // below min → 5
                "timeout_seconds": 999_999,  // above cap → 7200
                "check_timeout_seconds": 99_999, // above shell cap → 300
                "success": { "output_contains": "ok" }
            }),
            &cwd(),
        )
        .expect("parse");
        assert_eq!(config.every, Duration::from_secs(EVERY_MIN_SECS));
        assert_eq!(config.timeout, Duration::from_secs(TOTAL_TIMEOUT_CAP_SECS));
        assert_eq!(config.check_timeout, Duration::from_secs(MAX_TIMEOUT_SECS));
    }

    #[test]
    fn parse_rejects_a_config_missing_what_it_needs() {
        for (config, needle) in [
            (
                serde_json::json!({ "success": { "exit_code": 0 } }),
                "command",
            ),
            (serde_json::json!({ "command": "true" }), "success"),
        ] {
            let Err(err) = parse_monitor_config(&config, &cwd()) else {
                panic!("{config} was accepted");
            };
            assert!(err.contains(needle), "{config}: {err}");
        }
        let err = parse_monitor_config(
            &serde_json::json!({ "command": "true", "success": {} }),
            &cwd(),
        )
        .expect_err("empty predicate");
        assert!(err.contains("exit_code") || err.contains("output_contains"));
    }

    #[test]
    fn predicate_matches_exit_code_and_output() {
        let both = MonitorPredicate {
            exit_code: Some(0),
            output_contains: Some("done".to_string()),
        };
        assert!(both.matches(Some(0), "all done"));
        assert!(!both.matches(Some(1), "all done"));
        assert!(!both.matches(Some(0), "still running"));
        // Signal death (no exit code) never satisfies an exit_code requirement.
        assert!(!both.matches(None, "all done"));
    }

    #[test]
    fn predicate_output_only_ignores_exit_code() {
        let out = MonitorPredicate {
            exit_code: None,
            output_contains: Some("failed".to_string()),
        };
        assert!(out.matches(Some(1), "the build failed"));
        assert!(out.matches(None, "failed"));
        assert!(!out.matches(Some(0), "ok"));
    }

    #[test]
    fn combine_output_joins_both_streams() {
        assert_eq!(combine_output("out", "err"), "out\nerr");
        assert_eq!(combine_output("out", ""), "out");
        assert_eq!(combine_output("", "err"), "err");
        assert_eq!(combine_output("", ""), "");
    }

    #[test]
    fn retire_stale_marks_armed_records_only() {
        let mut session = SessionRecord::new("anthropic", "m", "/tmp");
        session.monitors.push(MonitorRecord {
            id: "a".to_string(),
            command: "cargo test".to_string(),
            status: MonitorStatus::Armed,
            created_at: 0,
            finished_at: None,
        });
        session.monitors.push(MonitorRecord {
            id: "b".to_string(),
            command: "already done".to_string(),
            status: MonitorStatus::Succeeded,
            created_at: 0,
            finished_at: Some(1),
        });
        let retired = Engine::retire_stale_monitor_records(&mut session);
        assert_eq!(retired, vec!["cargo test".to_string()]);
        assert_eq!(
            session.monitors[0].status,
            MonitorStatus::CancelledOnRestart
        );
        assert!(session.monitors[0].finished_at.is_some());
        // The already-terminal record is untouched.
        assert_eq!(session.monitors[1].status, MonitorStatus::Succeeded);
    }

    #[test]
    fn legacy_session_json_without_monitors_defaults_empty() {
        // A session file predating the monitors field must still load.
        let json = r#"{
            "id": "s", "created_at": 0, "updated_at": 0,
            "provider_name": "anthropic", "model_name": "m", "messages": []
        }"#;
        let restored: SessionRecord = serde_json::from_str(json).unwrap();
        assert!(restored.monitors.is_empty());
    }
}
