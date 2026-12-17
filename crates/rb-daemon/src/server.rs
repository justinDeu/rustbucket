//! The socket server: bind, accept, signals and shutdown, and the runtime
//! files the daemon owns.

use crate::*;
use std::os::unix::fs::{MetadataExt, PermissionsExt};

/// Classify an `accept()` error as transient (the daemon should log it and
/// keep serving) or fatal (the listener is broken). The transient set — the
/// process hitting its file-descriptor limit (`EMFILE`), the kernel hitting
/// its system-wide limit (`ENFILE`), or an interrupted syscall (`EINTR`) —
/// clears up on its own once resources free up, so tearing the daemon down
/// over them removes the socket + PID file and kills an otherwise healthy
/// process. Everything else (e.g. the listener socket going bad) is fatal.
fn is_transient_accept_error(err: &io::Error) -> bool {
    matches!(
        err.raw_os_error(),
        Some(libc::EMFILE) | Some(libc::ENFILE) | Some(libc::EINTR),
    )
}

/// Serve one client on `stream`, the daemon's end of a socket pair: a
/// client in the same process as the engine, with no socket file and no
/// listener. It ends when the client hangs up.
pub async fn serve_stream(stream: UnixStream, app: SharedApp, build_id: &str) -> Result<()> {
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    handle_connection(
        stream,
        app,
        Arc::new(shutdown_tx),
        shutdown_rx,
        Arc::new(AtomicUsize::new(1)),
        Arc::from(build_id),
        ConnLimits::default(),
    )
    .await
}

pub async fn run(
    config: AppConfig,
    app: SharedApp,
    build_id: &str,
    swaps: Option<Arc<dyn crate::control::server::SwapProcesses>>,
) -> Result<()> {
    // Tools run as the effective uid, so that is the one user who may drive
    // them. The socket file's owner could be whoever swapped the path.
    // SAFETY: geteuid has no preconditions and cannot fail.
    serve(config, app, build_id, unsafe { libc::geteuid() }, swaps).await
}

/// [`run`], admitting only connections from processes that run as
/// `owner_uid`.
async fn serve(
    config: AppConfig,
    app: SharedApp,
    build_id: &str,
    owner_uid: u32,
    swaps: Option<Arc<dyn crate::control::server::SwapProcesses>>,
) -> Result<()> {
    tokio::fs::create_dir_all(&config.paths.data_dir).await?;

    // All new launch paths hold this lease through teardown. Probing alone
    // races two starters, allowing one to unlink the other's live socket.
    let _lease = crate::runtime_lease::RuntimeLease::acquire(
        &config.socket_path.with_extension("runtime-lock"),
    )?;
    claim_socket(&config.socket_path).await?;
    let (control, mut control_events) =
        crate::control::server::Control::open(&config, &app, build_id, swaps).await?;
    // A dormant candidate binds its session socket but accepts on it only
    // after its generation commits and finishes starting.
    let mut serving = !control.dormant();
    if !serving {
        // The swap that started this daemon answers the parked calls.
        app.expect_parked_outcome(control.generation());
    }

    // The pid file goes first. A client treats an answering socket as "the
    // daemon is up" and may read the pid file at once (`server kill`, a
    // restart), so it must already be there. The runtime lease is held, so
    // no other daemon writes it meanwhile.
    write_pid_file(&config.pid_path).await?;
    let bound = bind_socket(&config.socket_path);
    let (listener, socket_identity) = match bound {
        Ok(bound) => bound,
        Err(error) => {
            // Nothing answers on the socket: take the pid file back, so a
            // failed start leaves no pid for a later client to wait on.
            let _ = tokio::fs::remove_file(&config.pid_path).await;
            return Err(error);
        }
    };

    // Warm the models.dev registry cache in the background. It only
    // benefits the next daemon start, so nothing waits for it.
    if serving {
        let app = app.clone();
        tokio::spawn(async move { app.warm_model_registry().await });
    }

    // The daemon is up: its VM's handlers hear it.
    if serving {
        app.announce_daemon_start(build_id).await;
        control.watch_pending();
        // An ordinary start: no swap answers a call parked before it, so
        // each is told the reload did not happen, and its turn goes on.
        control.settle_stale_parks();
    }

    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let mut sigint = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
    // A daemon started from a terminal gets SIGHUP when the terminal closes.
    // Left to its default it dies on the spot and leaves background jobs
    // running; shut down the same way a SIGTERM does.
    let mut sighup = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())?;

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let shutdown_tx = Arc::new(shutdown_tx);

    // Open client connections, reported through `GetVersion` so tooling
    // (e.g. `server kill`) can tell whether the daemon is in use.
    let connections = Arc::new(AtomicUsize::new(0));

    // Reported in `Welcome` and through `GetVersion`, so a client can tell a
    // daemon of another build.
    let build_id: Arc<str> = Arc::from(build_id);

    loop {
        let mut shutdown_rx_loop = shutdown_rx.clone();
        tokio::select! {
            _ = sigterm.recv() => break,
            _ = sigint.recv() => break,
            _ = sighup.recv() => break,
            _ = shutdown_rx_loop.changed() => {
                if *shutdown_rx_loop.borrow() {
                    break;
                }
            }
            accepted = control.listener.accept() => {
                match accepted {
                    Ok((stream, _)) => control.serve(stream),
                    Err(error) if is_transient_accept_error(&error) => {
                        tracing::warn!(%error, "transient supervisor accept error");
                        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                    }
                    Err(error) => {
                        tracing::error!(%error, "supervisor listener failed; shutting down");
                        break;
                    }
                }
            }
            Some(event) = control_events.recv() => match event {
                crate::control::server::ControlEvent::Exit => break,
                crate::control::server::ControlEvent::Committed => {
                    // The generation is durably committed. Nothing here may
                    // take the daemon down: log what fails and serve.
                    if let Err(error) = app.finish_dormant_start().await {
                        tracing::error!(error = %format!("{error:#}"), "committed generation did not finish starting");
                    }
                    app.announce_daemon_start(&build_id).await;
                    app.settle_daemon_events().await;
                    control.after_commit().await;
                    control.watch_pending();
                    let app = app.clone();
                    tokio::spawn(async move { app.warm_model_registry().await });
                    serving = true;
                }
            },
            accept = listener.accept(), if serving => {
                let (stream, _) = match accept {
                    Ok(conn) => conn,
                    // Transient errors — the process hitting its file-
                    // descriptor limit (EMFILE), the kernel hitting its
                    // system-wide limit (ENFILE), or an interrupted
                    // syscall (EINTR) — recover once resources free up.
                    // Killing the daemon over them (and tearing down its
                    // socket + PID file) is wrong, so log and keep serving.
                    // A short backoff avoids re-polling accept() in a tight
                    // loop while FDs stay exhausted.
                    Err(e) if is_transient_accept_error(&e) => {
                        tracing::warn!(error = %e, "transient accept error; keeping listener alive");
                        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                        continue;
                    }
                    // Anything else means the listener itself is broken;
                    // fall through to the normal shutdown + cleanup path.
                    Err(e) => {
                        tracing::error!(error = %e, "unrecoverable listener error; shutting down");
                        break;
                    }
                };
                if !peer_is(&stream, owner_uid) {
                    tracing::warn!("refused a connection from another user");
                    continue;
                }
                let app = app.clone();
                let shutdown_tx = shutdown_tx.clone();
                let shutdown_rx = shutdown_rx.clone();
                let connections = connections.clone();
                let build_id = build_id.clone();
                connections.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    let _ = handle_connection(
                        stream,
                        app,
                        shutdown_tx,
                        shutdown_rx,
                        connections.clone(),
                        build_id,
                        ConnLimits::default(),
                    )
                    .await;
                    connections.fetch_sub(1, Ordering::SeqCst);
                });
            }
        }
    }

    // A handoff checkpoint is immutable after attestation. Ordinary shutdown
    // hooks and best-effort saves must not rewrite it after the old exit.
    if control.checkpoint_is_final() {
        remove_runtime_files(&config.socket_path, &config.pid_path, socket_identity).await;
        return Ok(());
    }
    // Running turns stop at their next safe boundary first: the save below
    // waits on each session's lock, which a running turn holds, and a
    // restart's SIGKILL follows SIGTERM within seconds.
    app.stop_turns_for_shutdown(SHUTDOWN_TURN_GRACE, SHUTDOWN_CANCEL_SETTLE)
        .await;
    // Save all in-flight sessions before tearing down so no messages are lost.
    app.save_all_sessions().await;
    app.announce_daemon_stop().await;
    // Stop the MCP servers, each with its process group.
    app.close_all_mcp().await;
    // Cancel monitor timers and await their teardown so no check process group
    // is orphaned when the process exits (issue #94).
    app.shutdown_monitors().await;
    // Stop the background shell jobs, so none outlives the daemon.
    app.shutdown_jobs().await;

    remove_runtime_files(&config.socket_path, &config.pid_path, socket_identity).await;
    Ok(())
}

/// Write this process's id to `path` whole: a reader sees the old file or the
/// new one, never an empty one.
async fn write_pid_file(path: &Path) -> Result<()> {
    let tmp = path.with_extension("pid.tmp");
    tokio::fs::write(&tmp, std::process::id().to_string()).await?;
    if let Err(error) = tokio::fs::rename(&tmp, path).await {
        let _ = tokio::fs::remove_file(&tmp).await;
        return Err(error.into());
    }
    Ok(())
}

/// Bind the session socket, owner-only, and return it with its identity.
fn bind_socket(path: &Path) -> Result<(UnixListener, (u64, u64))> {
    let listener = UnixListener::bind(path)?;
    let identity = std::fs::metadata(path)?;
    let identity = (identity.dev(), identity.ino());
    // A connection drives sessions that run tools as this user, so only this
    // user may connect. The mode alone follows the umask and a permissive
    // `RUSTBUCKET_DATA_DIR`; the peer check also covers the gap before chmod.
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok((listener, identity))
}

/// How long shutdown lets running turns reach a safe boundary, and then how
/// long cancelled ones get to record it. Both fit inside the 5 s a restart
/// waits between SIGTERM and SIGKILL.
const SHUTDOWN_TURN_GRACE: std::time::Duration = std::time::Duration::from_secs(3);
const SHUTDOWN_CANCEL_SETTLE: std::time::Duration = std::time::Duration::from_secs(1);

/// Whether the process on the other end of `stream` runs as `uid`.
fn peer_is(stream: &UnixStream, uid: u32) -> bool {
    stream.peer_cred().is_ok_and(|cred| cred.uid() == uid)
}

/// Take the socket path for a daemon about to bind it. A socket that still
/// answers belongs to a live daemon: unlinking it would orphan that daemon
/// with no way to reach it, and `server kill` would only find the new one.
async fn claim_socket(path: &Path) -> Result<()> {
    if probe_socket(path).await {
        return Err(anyhow!("a daemon already answers on {}", path.display()));
    }
    if tokio::fs::try_exists(path).await.unwrap_or(false) {
        let _ = tokio::fs::remove_file(path).await;
    }
    Ok(())
}

async fn probe_socket(path: &Path) -> bool {
    UnixStream::connect(path).await.is_ok()
}

/// Remove the socket and the pid file this daemon wrote at startup.
async fn remove_runtime_files(socket_path: &Path, pid_path: &Path, identity: (u64, u64)) {
    // Even an older launcher or external replacement must not have its
    // runtime files removed by a departing generation.
    if let Ok(metadata) = tokio::fs::symlink_metadata(socket_path).await
        && (metadata.dev(), metadata.ino()) == identity
    {
        let _ = tokio::fs::remove_file(socket_path).await;
    }
    if tokio::fs::read_to_string(pid_path)
        .await
        .is_ok_and(|pid| pid.trim() == std::process::id().to_string())
    {
        let _ = tokio::fs::remove_file(pid_path).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rb_agent::session::SessionRecord;
    use rb_engine::bus::SessionBus;

    fn test_config() -> AppConfig {
        let tmp = rb_engine_testing::scratch_dir();
        rb_testing::assert_socket_path(&tmp.join("daemon.sock"));
        // Register the default provider — the engine fails fast on an
        // unregistered default provider (issue #82).
        std::fs::write(
            tmp.join("init.lua"),
            "rb.providers.register(\"anthropic\")\n",
        )
        .expect("write init.lua");
        let config = AppConfig {
            paths: rb_engine::config::Paths {
                sessions_dir: tmp.join("sessions"),
                login_lock_path: tmp.join("secrets.login.lock"),
                ..rb_engine::config::Paths::new(tmp.clone(), tmp.clone())
            },
            settings: rb_engine::config::Settings {
                provider: rb_engine::config::providers::ProviderId::Anthropic,
                model: "claude-sonnet-4-5".to_string(),
                max_retries: 0,
                max_retry_delay_secs: None,
                stream_idle_timeout_secs: 300,
                max_output_tokens: None,
                reasoning_effort: rb_providers::ReasoningEffort::default(),
                max_concurrent_spawns: 5,
                max_spawn_depth: 3,
                max_tool_result_chars: 100_000,
                compaction: Default::default(),
                snapshots: Default::default(),
                models_path_override: None,
                models_url: None,
                models_fetch_enabled: true,
                add_dirs: Vec::new(),
            },
            socket_path: tmp.join("daemon.sock"),
            pid_path: tmp.join("daemon.pid"),
        };
        rb_engine_testing::store_env_key(&config.paths, "ANTHROPIC_API_KEY", "test-key");
        config
    }

    /// Build an app with a single in-memory session plus a live bus, ready
    /// for attach/ownership tests. Returns the app and the session id.
    async fn app_with_live_session() -> (SharedApp, String) {
        let app: SharedApp =
            Arc::new(rb_engine_testing::build_engine(test_config()).expect("build_engine"));
        let s = SessionRecord::new("anthropic", "claude-sonnet-4-5", "/tmp");
        let session_id = s.id.clone();
        app.insert_session_for_test(s).await;
        app.insert_bus_for_test(&session_id, Arc::new(SessionBus::new(&session_id)))
            .await;
        (app, session_id)
    }

    /// The message of the `Error` a refused batch approval is answered with.
    fn refusal(turn: Result<ApprovalTurn, ServerEvent>) -> Vec<String> {
        match turn {
            Ok(_) => Vec::new(),
            Err(ServerEvent::Error { message, .. }) => vec![message],
            Err(other) => panic!("expected an Error, got {other:?}"),
        }
    }

    // Settings belong to the input owner: a read-only attacher, or a
    // connection that never attached, must not change the session.
    #[tokio::test]
    async fn session_settings_need_input_ownership() {
        let (app, session_id) = app_with_live_session().await;
        let (owner_tx, _owner_rx) = mpsc::unbounded_channel();
        let (owner, _) = app
            .attach_writer(&session_id, owner_tx)
            .await
            .expect("owner");
        let (obs_tx, _obs_rx) = mpsc::unbounded_channel();
        let (observer, _) = app
            .attach_writer(&session_id, obs_tx)
            .await
            .expect("observer");

        let connection = |client_id: Option<u64>| {
            let mut attachments = Attachments::default();
            if let Some(id) = client_id {
                attachments.by_session.insert(session_id.clone(), id);
            }
            Arc::new(Mutex::new(attachments))
        };

        let allowed =
            require_input_owner(&app, &connection(Some(owner.client_id)), &session_id).await;
        assert!(allowed.is_ok());
        for client in [Some(observer.client_id), None] {
            let refused = require_input_owner(&app, &connection(client), &session_id).await;
            let message = refused.expect_err("not the owner").to_string();
            assert!(message.contains("owned by another client"), "{message}");
        }
    }

    // `GetSessionStatus` tells a client whether opening a saved session
    // would take it from another client.
    #[tokio::test]
    async fn session_status_reports_who_holds_the_session() {
        let (app, session_id) = app_with_live_session().await;
        let status = |activity: rb_engine::SessionActivity| (activity.live, activity.held);

        assert_eq!(status(app.session_status(&session_id).await), (true, false));
        let (tx, _rx) = mpsc::unbounded_channel();
        let (handle, _) = app.attach_writer(&session_id, tx).await.expect("attach");
        assert_eq!(status(app.session_status(&session_id).await), (true, true));
        app.detach_writer(&session_id, handle.client_id).await;
        assert_eq!(status(app.session_status(&session_id).await), (true, false));
        assert_eq!(status(app.session_status("unknown").await), (false, false));
    }

    // A batch approval resumes the agent loop, so a connection that is not
    // the session's input owner must be rejected before any continuation
    // runs — otherwise a second connection could drive another's session.
    #[tokio::test]
    async fn batch_approval_rejected_from_non_owner_connection() {
        let (app, session_id) = app_with_live_session().await;

        // First attacher owns input; the second is read-only.
        let (owner_tx, _owner_rx) = mpsc::unbounded_channel();
        let (_obs_handle, _) = app
            .attach_writer(&session_id, owner_tx)
            .await
            .expect("owner");
        let (obs_tx, _obs_rx) = mpsc::unbounded_channel();
        let (obs_handle, _) = app
            .attach_writer(&session_id, obs_tx)
            .await
            .expect("observer");
        assert!(!obs_handle.is_input_owner, "second attacher is read-only");

        // This connection is the read-only observer.
        let mut attachments = Attachments::default();
        attachments
            .by_session
            .insert(session_id.clone(), obs_handle.client_id);
        let attachments = Arc::new(Mutex::new(attachments));
        let turn = begin_batch_approval(&app, &attachments, &session_id).await;
        let errors = refusal(turn);
        assert!(
            errors.iter().any(|m| m.contains("owned by another client")),
            "non-owner batch approval should be rejected; got {errors:?}"
        );
        // No continuation token was registered.
        assert_eq!(app.running_turns(), 0);
    }

    // A concurrent in-flight turn must block a batch approval: without the
    // guard the approval would overwrite the active cancel token and spawn
    // a second agent loop over the same transcript, corrupting it.
    #[tokio::test]
    async fn batch_approval_rejected_while_turn_in_flight() {
        let (app, session_id) = app_with_live_session().await;

        // This connection is the input owner.
        let (owner_tx, _owner_rx) = mpsc::unbounded_channel();
        let (owner_handle, _) = app
            .attach_writer(&session_id, owner_tx)
            .await
            .expect("owner");
        assert!(owner_handle.is_input_owner);

        let mut attachments = Attachments::default();
        attachments
            .by_session
            .insert(session_id.clone(), owner_handle.client_id);
        let attachments = Arc::new(Mutex::new(attachments));

        // Simulate a turn already in flight for this session.
        let in_flight = CancellationToken::new();
        app.hold_turn_for_test(&session_id, in_flight.clone());

        let turn = begin_batch_approval(&app, &attachments, &session_id).await;
        let errors = refusal(turn);
        assert!(
            errors.iter().any(|m| m.contains("already in progress")),
            "batch approval during an in-flight turn should be rejected; got {errors:?}"
        );
        // The existing turn's cancel token must be untouched (not overwritten):
        // cancelling the token in the map reaches the in-flight handle.
        let still = app.turn_token_for_test(&session_id);
        let still = still.expect("in-flight cancel token must stay registered");
        still.cancel();
        assert!(
            in_flight.is_cancelled(),
            "in-flight cancel token must not be overwritten"
        );
    }

    #[test]
    fn transient_accept_errors_are_classified_as_recoverable() {
        use std::io;
        // EMFILE/ENFILE: out of file descriptors — must not kill the daemon.
        assert!(is_transient_accept_error(&io::Error::from_raw_os_error(
            libc::EMFILE
        )));
        assert!(is_transient_accept_error(&io::Error::from_raw_os_error(
            libc::ENFILE
        )));
        // EINTR: interrupted syscall — retry, don't die.
        assert!(is_transient_accept_error(&io::Error::from_raw_os_error(
            libc::EINTR
        )));
        // Genuinely broken-listener errors are fatal.
        assert!(!is_transient_accept_error(&io::Error::from_raw_os_error(
            libc::EBADF
        )));
        assert!(!is_transient_accept_error(&io::Error::other("boom")));
    }

    #[tokio::test]
    async fn a_socket_that_answers_is_left_alone() {
        let dir = rb_testing::TestDir::new();
        let path = dir.socket("live.sock");
        let _live = UnixListener::bind(&path).unwrap();
        assert!(claim_socket(&path).await.is_err());
        assert!(path.exists(), "a live daemon's socket must not be unlinked");
    }

    #[tokio::test]
    async fn a_dead_socket_file_is_cleared_for_the_new_daemon() {
        let dir = rb_testing::TestDir::new();
        let path = dir.socket("dead.sock");
        // A socket file that nothing listens on. A dropped stream listener
        // made it, and a process another test forked in the meantime kept
        // the listening descriptor until its exec, so the probe connected
        // and the claim refused. A datagram socket never accepts a stream
        // connection, whoever holds it.
        drop(std::os::unix::net::UnixDatagram::bind(&path).unwrap());
        assert!(path.exists());
        claim_socket(&path).await.unwrap();
        assert!(!path.exists());
        claim_socket(&path).await.unwrap();
    }

    // Regression: the socket took its mode from the umask, so a umask of 002
    // or 000 let other users connect and approve tool calls as this user.
    #[tokio::test]
    async fn the_socket_admits_only_its_owner() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        // SAFETY: geteuid has no preconditions and cannot fail.
        let me = unsafe { libc::geteuid() };
        for (owner, admitted) in [(me, true), (me.wrapping_add(1), false)] {
            let mut config = test_config();
            config.settings.models_fetch_enabled = false;
            let socket = config.socket_path.clone();
            let app: SharedApp =
                Arc::new(rb_engine_testing::build_engine(config.clone()).expect("build_engine"));
            let server = tokio::spawn(serve(config, app, "test", owner, None));
            let mut stream = None;
            for _ in 0..500 {
                if let Ok(connected) = UnixStream::connect(&socket).await {
                    stream = Some(connected);
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            let mut stream = stream.expect("the server binds its socket");
            let mode = std::fs::metadata(&socket).unwrap().permissions().mode() & 0o777;
            // An admitted client that opens with something other than hello
            // is answered with an error. A refused one is hung up on, which
            // may fail the write or the read.
            let _ = stream.write_all(b"not a hello\n").await;
            let mut reply = Vec::new();
            let _ = stream.read_to_end(&mut reply).await;
            server.abort();
            assert_eq!(mode, 0o600);
            assert_eq!(
                !reply.is_empty(),
                admitted,
                "owner {owner}, we are {me}: {}",
                String::from_utf8_lossy(&reply)
            );
        }
    }

    // Regression: the pid file was written after the socket was bound, so a
    // client that connected the moment the socket answered (that is how
    // `ensure_daemon_running` decides the daemon is up) could find no pid
    // file. The pid file must exist before the socket answers.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn the_pid_file_exists_before_the_socket_answers() {
        // SAFETY: geteuid has no preconditions and cannot fail.
        let me = unsafe { libc::geteuid() };
        for round in 0..5 {
            let mut config = test_config();
            config.settings.models_fetch_enabled = false;
            let (socket, pid_path) = (config.socket_path.clone(), config.pid_path.clone());
            let app: SharedApp =
                Arc::new(rb_engine_testing::build_engine(config.clone()).expect("build_engine"));
            let server = tokio::spawn(serve(config, app, "test", me, None));
            let mut answered = false;
            for _ in 0..200_000 {
                if std::os::unix::net::UnixStream::connect(&socket).is_ok() {
                    answered = true;
                    break;
                }
                tokio::task::yield_now().await;
            }
            assert!(answered, "round {round}: the socket never answered");
            let pid = std::fs::read_to_string(&pid_path);
            server.abort();
            let pid = pid.unwrap_or_else(|e| panic!("round {round}: socket up, pid file: {e}"));
            assert_eq!(pid.trim(), std::process::id().to_string());
        }
    }
}
