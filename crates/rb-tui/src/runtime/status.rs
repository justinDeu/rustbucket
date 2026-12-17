//! What the runtime keeps for the status line: the daemon link and its
//! reconnect run.
//!
//! The loop never waits on a socket. A dropped connection starts a
//! [`ReconnectHandle`] task. Its updates arrive on the loop's `select!`, and
//! the loop keeps drawing and taking input meanwhile. Input that cannot be
//! sent yet stays in the input box.

use super::*;
use crate::lua::ToastLevel;
use rb_client::reconnect::{
    Backoff, LinkPhase, LinkView, MAX_ATTEMPTS, ReattachKind, Reattached, ReconnectHandle,
    ReconnectUpdate, ResumeTarget, build_mismatch,
};
use rb_ipc::TranscriptMessage;

pub(super) struct StatusState {
    /// The run in progress, if any. `None` while connected and after a run
    /// gave up.
    pub(super) attaching: Option<String>,
    pub(super) attach_failed: bool,
    /// The child to open once an attach to its session's tree is accepted:
    /// `rustbucket attach` was given the id of a child agent.
    pub(super) attach_focus: Option<String>,
    /// Who detached this client from its session, once another client did:
    /// the loop ends and the message is printed after the terminal is back.
    /// The session it was detached from, and the line to print.
    pub(super) detached: Option<(String, String)>,
    pub(super) reconnect: Option<ReconnectHandle>,
    /// This client asked the daemon to shut down, so the next drop is
    /// expected and the old daemon needs a moment to exit.
    restart_requested: bool,
    /// A turn was running when the connection dropped.
    turn_interrupted: bool,
    pub(super) backoff: Backoff,
    pub(super) max_attempts: u32,
    /// This client's build, compared with the one the daemon reports.
    build_id: String,
    announced_build: Option<String>,
}

impl StatusState {
    /// The daemon said it exits for a successor: the drop that follows is
    /// expected, and the old daemon needs a moment to go.
    pub(super) fn expect_restart(&mut self) {
        self.restart_requested = true;
    }

    pub(super) fn new(build_id: String) -> Self {
        Self {
            attaching: None,
            attach_failed: false,
            attach_focus: None,
            detached: None,
            reconnect: None,
            restart_requested: false,
            turn_interrupted: false,
            backoff: Backoff::default(),
            max_attempts: MAX_ATTEMPTS,
            build_id,
            announced_build: None,
        }
    }
}

/// The next update of the reconnect run, pending forever when none runs.
pub(super) async fn next_update(run: &mut Option<ReconnectHandle>) -> Option<ReconnectUpdate> {
    match run.as_mut() {
        Some(handle) => handle.recv().await,
        None => std::future::pending().await,
    }
}

impl TuiRuntime {
    /// The state a client starts in: connected, with the build the daemon
    /// reported at connect.
    pub(super) fn connected_view(&self) -> LinkView {
        LinkView {
            build_mismatch: build_mismatch(self.client.daemon_version(), &self.status.build_id),
            ..LinkView::default()
        }
    }

    pub(super) fn link_connected(&self) -> bool {
        !self.status.attach_failed && self.snapshot.connection.is_connected()
    }

    /// A reconnect to the same build should not reopen a dismissed dialog.
    pub(super) fn announce_build_mismatch(&mut self) {
        let Some(mismatch) = self.snapshot.connection.build_mismatch.clone() else {
            self.status.announced_build = None;
            return;
        };
        if self.status.announced_build.as_ref() != Some(&mismatch.daemon) {
            self.status.announced_build = Some(mismatch.daemon.clone());
            self.fire_ui_event("daemon.build_changed", || {
                serde_json::json!({
                    "daemon": mismatch.daemon, "client": mismatch.client
                })
            });
        }
    }

    /// A short confirmation, routed like rb.ui.notify. The message history
    /// keeps it without adding a row to the conversation.
    pub(super) fn confirmation(&mut self, text: &str) {
        self.host_notice(super::lua_ui::HostNotice::notify(crate::lua::Toast {
            text: text.into(),
            level: ToastLevel::Info,
            timeout_ms: None,
            desktop: false,
            source: "ui".into(),
        }));
    }

    /// A notice already shown on screen. Keep the event and message
    /// history for scripts even when the status line owns the display.
    fn echo_notice(&mut self, text: &str, level: ToastLevel) {
        self.fire_ui_event(
            "notice",
            || serde_json::json!({ "text": text, "level": level.as_str(), "source": "ui" }),
        );
        self.host_notice(super::lua_ui::HostNotice::ui(text.into(), level));
    }

    pub(super) fn notice(&mut self, text: impl Into<String>) {
        self.transcript_notice(ToastLevel::Info, text.into());
    }

    pub(super) fn failure(&mut self, text: impl Into<String>) {
        self.transcript_notice(ToastLevel::Error, text.into());
    }

    pub(super) fn warning(&mut self, text: impl Into<String>) {
        self.transcript_notice(ToastLevel::Warn, text.into());
    }

    /// Keep the original words for event handlers. The searchable transcript
    /// carries the same severity prefix as the daemon's plain diagnostics.
    fn transcript_notice(&mut self, level: ToastLevel, mut text: String) {
        if text.trim().is_empty() {
            return;
        }
        self.echo_notice(&text, level);
        match level {
            ToastLevel::Info => {}
            ToastLevel::Warn => text.insert_str(0, "warning: "),
            ToastLevel::Error => text.insert_str(0, "error: "),
        }
        self.snapshot
            .transcript
            .messages
            .push(TranscriptMessage::system_text(text));
    }

    /// Put a structured command answer in the transcript. A msg layer that
    /// claims the notice shows the block itself; without one the transcript
    /// is where the answer lands.
    pub(super) fn report(&mut self, block: rb_schema::transcript::ContentBlock) {
        use rb_schema::transcript::ContentBlock;
        let text = match &block {
            ContentBlock::CommandNotice {
                title,
                lines,
                command,
                ..
            } => title
                .clone()
                .or_else(|| lines.first().cloned())
                .or_else(|| command.clone())
                .unwrap_or_default(),
            _ => String::new(),
        };
        self.fire_ui_event(
            "notice",
            || serde_json::json!({ "text": text, "level": "info", "source": "ui" }),
        );
        if !text.is_empty()
            && self.claim_notice(super::lua_ui::HostNotice::command(text, block.clone()))
        {
            // The claim's view says where the block lands, as an effect: take
            // it up now, so the answer is in the transcript before the next
            // frame (and before whoever called us looks).
            self.sync_effects();
            return;
        }
        self.report_block(block);
    }

    /// Append a content block to the transcript, nothing else: the msg
    /// layer's `transcript` view says the block is wanted there.
    pub(super) fn report_block(&mut self, block: rb_schema::transcript::ContentBlock) {
        use rb_schema::transcript::{Role, TranscriptMessage};
        self.snapshot
            .transcript
            .messages
            .push(TranscriptMessage::new(Role::System, vec![block]));
    }

    /// The daemon connection dropped: start getting it back.
    pub(super) fn begin_reconnect(&mut self) -> Result<()> {
        if self.status.attaching.is_some() {
            self.fail_attach("daemon disconnected during attach".into());
            return Err(anyhow!("daemon disconnected during attach"));
        }
        self.begin_reconnect_with("lost the daemon connection, reconnecting\u{2026}")
    }

    fn begin_reconnect_with(&mut self, lost_notice: &str) -> Result<()> {
        // Scoped watches belong to the lost connection. Retain their final view,
        // but never treat a reconnect of the parent as a resumed child watch.
        if let Some(observation) = &mut self.snapshot.observation {
            observation.ended = true;
        }
        if self.status.reconnect.is_some() {
            return Ok(());
        }
        let Some(session_id) = self.snapshot.session_id.clone() else {
            return Err(anyhow!("daemon disconnected before a session opened"));
        };
        let resume = ResumeTarget {
            from_seq: self.client.last_seq(&session_id),
            session_id,
            provider: self.snapshot.provider.current.clone().unwrap_or_default(),
            model: self.snapshot.model.current.clone().unwrap_or_default(),
            cwd: self.snapshot.working_dir.clone().unwrap_or_else(|| {
                std::env::current_dir()
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_else(|_| ".".into())
            }),
            plugin_dirs: self.plugin_dirs.clone(),
            unlock: self.unlock,
        };
        self.mode_list_requested = None;
        self.lua_ui.overlays.clear();
        self.status.turn_interrupted = self.is_agent_running();
        let after_restart = std::mem::take(&mut self.status.restart_requested);
        self.snapshot.daemon.connected = false;
        self.snapshot.daemon.status = "reconnecting".into();
        self.snapshot.connection = LinkView {
            phase: LinkPhase::Reconnecting,
            attempt: 1,
            max_attempts: self.status.max_attempts,
            ..LinkView::default()
        };
        if !after_restart {
            self.echo_notice(lost_notice, ToastLevel::Info);
        }
        self.status.reconnect = Some(self.client.reconnect(
            resume,
            self.status.backoff.clone(),
            self.status.max_attempts,
            after_restart,
            Some(self.status.build_id.clone()),
        ));
        Ok(())
    }

    /// `/reconnect`: try again after a run gave up.
    pub(super) fn reconnect_now(&mut self) -> Result<()> {
        match self.snapshot.connection.phase {
            LinkPhase::Connected => {
                self.snapshot.daemon.status = "already connected".into();
                Ok(())
            }
            LinkPhase::Reconnecting => {
                self.snapshot.daemon.status = "already reconnecting".into();
                Ok(())
            }
            LinkPhase::GaveUp => self.begin_reconnect_with("reconnecting\u{2026}"),
        }
    }

    /// `/restart-daemon`: shut the daemon down. The drop that follows starts
    /// the reconnect run, which launches the daemon of this build.
    pub(super) async fn restart_daemon(&mut self) -> Result<()> {
        if !self.link_connected() {
            self.snapshot.daemon.status = "not connected, use /reconnect".into();
            return Ok(());
        }
        self.status.restart_requested = true;
        self.client.send(ClientRequest::Shutdown).await?;
        Ok(())
    }

    pub(super) fn reconnecting(&self) -> bool {
        self.status.reconnect.is_some()
    }

    /// Apply what the run reported. `None` means the run ended.
    pub(super) async fn apply_reconnect_update(
        &mut self,
        update: Option<ReconnectUpdate>,
    ) -> Result<()> {
        match update {
            Some(ReconnectUpdate::State(view)) => {
                if view.phase == LinkPhase::GaveUp {
                    let error = view.error.clone().unwrap_or_default();
                    self.snapshot.daemon.status = "offline".into();
                    self.failure(format!(
                        "could not reconnect after {} attempts: {error}. \
                         /reconnect tries again, /exit quits. With a draft in the \
                         box, pick them from the palette (Ctrl-P) to keep it.",
                        view.attempt
                    ));
                }
                // `Connected` is followed at once by the finished run, which
                // owns the switch.
                if view.phase != LinkPhase::Connected {
                    self.snapshot.connection = view;
                }
            }
            Some(ReconnectUpdate::Done(done)) => self.finish_reconnect(*done).await?,
            None => self.status.reconnect = None,
        }
        Ok(())
    }

    async fn finish_reconnect(&mut self, done: Reattached) -> Result<()> {
        self.status.reconnect = None;
        let resumed = done.kind == ReattachKind::Resumed;
        // A resumed stream goes on where it stopped: the turn in progress,
        // if any, was not interrupted.
        let turn_interrupted = std::mem::take(&mut self.status.turn_interrupted) && !resumed;
        self.client = done.client;

        // Whatever the old connection was in the middle of is over, unless
        // the daemon kept every event since: then they are queued on the new
        // client and pick up from there. Otherwise a turn that still runs on
        // the daemon streams again from its next event.
        if !resumed {
            self.snapshot.transcript.streaming = Default::default();
            self.snapshot.live_output.clear();
            self.snapshot.approval.batch.clear();
            self.surface.parent_approval_ids.clear();
            self.surface.staged_approvals.clear();
            self.surface.waiting_since = None;
            self.surface.approval_expanded = false;
            if self.surface.mode == "approval" {
                self.surface.mode = self
                    .surface
                    .mode_before_approval
                    .take()
                    .unwrap_or_else(|| "insert".to_string());
            }
        }
        if done.kind == ReattachKind::Reopened {
            self.snapshot.runs.by_id.clear();
            self.snapshot.runs.active_count = 0;
        }

        let planned = self.snapshot.daemon.restarting.is_some();
        self.snapshot.daemon.swap = None;
        self.handle_server_event(done.resync).await?;
        for event in done.rest {
            self.handle_server_event(event).await?;
        }

        self.snapshot.daemon.connected = true;
        self.snapshot.daemon.status = "ready".into();
        self.snapshot.connection = LinkView {
            build_mismatch: build_mismatch(done.daemon_version.as_deref(), &self.status.build_id),
            ..LinkView::default()
        };
        self.snapshot.daemon.restarting = None;
        if turn_interrupted {
            self.warning("reconnected. The turn in progress was interrupted.");
        } else if !planned {
            self.echo_notice("reconnected.", ToastLevel::Info);
        }
        self.announce_build_mismatch();

        // What waited behind the lost turn would wait for a `TurnReady` that
        // never comes. The daemon kept the messages it was sent and starts
        // none by itself after a restart: ask it to, as that event would. A
        // command held here runs instead when no message waits.
        if done.kind == ReattachKind::Reopened {
            if !self.snapshot.queue.is_empty() {
                if let Some(session_id) = self.snapshot.session_id.clone() {
                    self.client
                        .send(ClientRequest::RunQueue { session_id })
                        .await?;
                }
            } else if !self.surface.deferred_commands.is_empty() {
                let text = self.surface.deferred_commands.remove(0);
                let text = text.trim().to_string();
                if !text.is_empty() {
                    self.handle_user_input(text).await?;
                }
            }
        }

        // A message whose `InputAdmitted` the lost link never delivered goes
        // out again under its own id: the daemon admits an id once, so one
        // the old link did deliver is answered a duplicate and one it did
        // not is admitted now — the message is neither lost nor sent twice.
        // Only input is replayed. An approval the user answered is not: its
        // card came back with the resync, and the user answers it again if
        // it still waits.
        self.retry_pending_submissions().await;
        // An update replaced this client's binary: the new one takes over,
        // once what this client held went out to the daemon.
        self.reexec_if_replaced().await;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{TEST_BUILD, make_runtime_with_client, test_client_disconnected};
    use super::*;
    use rb_client::client::{DaemonClient, Launcher};
    use rb_client::link::MemoryDaemon;
    use rb_client::reconnect::testing::{FakeDaemon, serve, serve_link};
    use std::sync::Arc;
    use tokio::net::UnixListener;

    fn fast_backoff() -> Backoff {
        Backoff {
            after_restart: Duration::from_millis(1),
            base: Duration::from_millis(5),
            cap: Duration::from_millis(20),
            jitter: Duration::ZERO,
        }
    }

    fn fake(version: &str, messages: Vec<rb_ipc::TranscriptMessage>) -> FakeDaemon {
        FakeDaemon {
            holds_session: false,
            replays: false,
            version: version.into(),
            seen: Arc::default(),
            messages,
        }
    }

    /// A runtime whose daemon already hung up, with a second daemon ready to
    /// take over when it reconnects.
    async fn runtime_with_successor(
        version: &str,
        messages: Vec<rb_ipc::TranscriptMessage>,
    ) -> (MemoryDaemon, TuiRuntime) {
        let (client, lost) = test_client_disconnected().await;
        let mut runtime = make_runtime_with_client(client);
        runtime.status.backoff = fast_backoff();
        runtime.snapshot.provider.current = Some("p".into());
        runtime.snapshot.model.current = Some("m".into());
        serve_link(lost.successor(version), fake(version, messages));
        (lost, runtime)
    }

    async fn settle(runtime: &mut TuiRuntime) {
        while runtime.reconnecting() {
            let update = next_update(&mut runtime.status.reconnect).await;
            runtime.apply_reconnect_update(update).await.unwrap();
        }
    }

    #[tokio::test]
    async fn a_dropped_connection_shows_reconnecting_and_keeps_the_typed_message() {
        let (_dir, mut runtime) = runtime_with_successor(TEST_BUILD, vec![]).await;
        runtime.surface.input.text = "half a thought".into();
        runtime.surface.input.cursor = 4;

        runtime.begin_reconnect().unwrap();
        assert!(runtime.reconnecting());
        assert!(!runtime.link_connected());
        let view = &runtime.snapshot.connection;
        assert_eq!(view.phase, LinkPhase::Reconnecting);
        assert_eq!(view.attempt, 1);

        // Enter while offline sends nothing and keeps the text and cursor.
        runtime
            .handle_input_action(InputAction::Submit)
            .await
            .unwrap();
        assert_eq!(runtime.surface.input.text, "half a thought");
        assert_eq!(runtime.surface.input.cursor, 4);
        assert!(runtime.snapshot.daemon.status.starts_with("offline"));
    }

    /// A TUI started with `--dangerous` reopens its session with the flag
    /// after the daemon restarted, and one started without it does not.
    #[tokio::test]
    async fn a_reconnect_that_reopens_the_session_unlocks_it_when_the_launch_did() {
        for dangerous in [false, true] {
            let (client, lost) = test_client_disconnected().await;
            let mut runtime = make_runtime_with_client(client);
            runtime.status.backoff = fast_backoff();
            runtime.snapshot.provider.current = Some("p".into());
            runtime.snapshot.model.current = Some("m".into());
            runtime.unlock = dangerous;
            let daemon = fake(TEST_BUILD, vec![]);
            let seen = daemon.seen.clone();
            serve_link(lost.successor(TEST_BUILD), daemon);

            runtime.begin_reconnect().unwrap();
            settle(&mut runtime).await;

            let open = if dangerous {
                "OpenSession(unlock)"
            } else {
                "OpenSession"
            };
            assert!(
                seen.lock().unwrap().contains(&open.to_string()),
                "{:?}",
                seen.lock().unwrap()
            );
        }
    }

    /// A daemon blip clears the overlays without closing them. The startup
    /// picker of `--resume --dangerous` is gone with them, and a session
    /// picker opened afterwards is another instance: it cannot make the pick
    /// the flag waits for.
    #[tokio::test]
    async fn a_reconnect_that_clears_the_startup_picker_leaves_the_flag_without_a_picker() {
        let (_dir, mut runtime) = runtime_with_successor(TEST_BUILD, vec![]).await;
        runtime.launch_wait = LaunchWait::Picker(None);
        runtime.lua.open_builtin_picker("session").unwrap();
        runtime.pump_ui_effects().await.unwrap();
        let LaunchWait::Picker(Some(startup)) = runtime.launch_wait else {
            panic!(
                "the startup picker was not noted: {:?}",
                runtime.launch_wait
            );
        };

        runtime.begin_reconnect().unwrap();
        assert!(runtime.lua_ui.overlays.is_empty(), "the blip cleared it");
        runtime.lua.forget_overlay("session");
        settle(&mut runtime).await;

        runtime.lua.open_builtin_picker("session").unwrap();
        runtime.pump_ui_effects().await.unwrap();
        let reopened = runtime
            .lua_ui
            .overlays
            .last()
            .expect("a session picker")
            .seq;
        assert_ne!(reopened, startup, "another instance");
        assert_eq!(runtime.launch_wait, LaunchWait::Picker(Some(startup)));
    }

    #[tokio::test]
    async fn reconnect_resyncs_the_transcript_and_ends_the_lost_turn() {
        use rb_ipc::{Role, TranscriptMessage};
        let saved = vec![TranscriptMessage::user_text("from disk")];
        let (_dir, mut runtime) = runtime_with_successor(TEST_BUILD, saved).await;
        runtime.snapshot.transcript.messages = vec![TranscriptMessage::user_text("stale")];
        runtime.snapshot.transcript.streaming.waiting = true;
        runtime.snapshot.transcript.streaming.text = "half a reply".into();
        runtime.surface.waiting_since = Some(Instant::now());
        runtime.surface.mode_before_approval = Some("insert".into());
        runtime.surface.mode = "approval".into();
        runtime.surface.input.text = "next question".into();

        runtime.begin_reconnect().unwrap();
        settle(&mut runtime).await;

        assert!(runtime.link_connected());
        assert!(runtime.snapshot.daemon.connected);
        let texts: Vec<_> = runtime
            .snapshot
            .transcript
            .messages
            .iter()
            .map(|m| (m.role, rb_client::view::search::collect_search_text(m)))
            .collect();
        assert_eq!(texts[0], (Role::User, "from disk".to_string()));
        assert!(
            texts
                .last()
                .unwrap()
                .1
                .contains("The turn in progress was interrupted"),
            "{texts:?}"
        );
        assert!(!runtime.is_agent_running());
        assert_eq!(runtime.surface.mode, "insert");
        assert_eq!(runtime.surface.input.text, "next question");
        assert_eq!(runtime.snapshot.daemon.status, "ready");

        // The swapped-in client talks to the new daemon.
        runtime
            .client
            .send(ClientRequest::GetVersion)
            .await
            .unwrap();
        assert!(matches!(
            runtime.client.next_event().await,
            Some(ServerEvent::VersionInfo { .. })
        ));
    }

    /// A daemon that kept the session's events since the last one this
    /// client saw resumes the stream: the reply in progress stays, and
    /// nothing was interrupted.
    #[tokio::test]
    async fn a_resumed_stream_keeps_the_turn_in_progress() {
        let (client, lost) = test_client_disconnected().await;
        let mut runtime = make_runtime_with_client(client);
        runtime.status.backoff = fast_backoff();
        runtime.snapshot.session_id = Some("s-1".into());
        serve_link(
            lost.successor(TEST_BUILD),
            FakeDaemon {
                holds_session: true,
                replays: true,
                ..fake(TEST_BUILD, vec![])
            },
        );
        runtime.snapshot.transcript.streaming.waiting = true;
        runtime.snapshot.transcript.streaming.text = "half a reply".into();
        runtime.surface.waiting_since = Some(Instant::now());

        runtime.begin_reconnect().unwrap();
        settle(&mut runtime).await;

        assert!(runtime.link_connected());
        assert_eq!(runtime.snapshot.transcript.streaming.text, "half a reply");
        assert!(runtime.snapshot.transcript.streaming.waiting);
        assert!(runtime.snapshot.transcript.messages.is_empty());
    }

    #[tokio::test]
    async fn an_idle_reconnect_stays_out_of_the_transcript() {
        let (_dir, mut runtime) = runtime_with_successor(TEST_BUILD, vec![]).await;
        runtime.begin_reconnect().unwrap();
        settle(&mut runtime).await;
        assert!(runtime.snapshot.transcript.messages.is_empty());
    }

    #[tokio::test]
    async fn a_compatible_build_change_is_dismissible_once_and_keeps_the_draft() {
        let (_dir, mut runtime) = runtime_with_successor("0.0.0+older", vec![]).await;
        runtime.begin_reconnect().unwrap();
        settle(&mut runtime).await;

        let mismatch = runtime
            .snapshot
            .connection
            .build_mismatch
            .clone()
            .expect("mismatch recorded");
        assert_eq!(mismatch.daemon, "0.0.0+older");
        runtime.surface.input.text = "keep this draft".into();
        runtime.pump_ui_effects().await.unwrap();
        let draw = |runtime: &mut TuiRuntime| {
            let mut terminal =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 30)).unwrap();
            terminal.draw(|frame| runtime.draw(frame).unwrap()).unwrap();
            format!("{:?}", terminal.backend().buffer())
        };
        let screen = draw(&mut runtime);
        assert!(screen.contains("Server build changed"), "{screen}");
        assert!(screen.contains("0.0.0+older"));
        runtime
            .handle_key(crossterm::event::KeyCode::Esc.into())
            .await
            .unwrap();
        runtime.announce_build_mismatch();
        runtime.pump_ui_effects().await.unwrap();
        assert!(!draw(&mut runtime).contains("Server build changed"));
        assert_eq!(runtime.surface.input.text, "keep this draft");
        assert!(runtime.snapshot.connection.build_mismatch.is_some());
    }

    #[tokio::test]
    async fn giving_up_leaves_the_tui_open_and_reconnect_tries_again() {
        let (client, lost) = test_client_disconnected().await;
        let mut runtime = make_runtime_with_client(client);
        runtime.status.backoff = fast_backoff();
        runtime.status.max_attempts = 2;
        runtime.snapshot.provider.current = Some("p".into());
        runtime.snapshot.model.current = Some("m".into());

        runtime.begin_reconnect().unwrap();
        settle(&mut runtime).await;
        // The channel closes after the final state, which ends the run.
        assert!(!runtime.reconnecting());
        let view = runtime.snapshot.connection.clone();
        assert_eq!(view.phase, LinkPhase::GaveUp);
        assert_eq!(view.attempt, 2);
        assert!(!runtime.link_connected());
        let last = runtime.snapshot.transcript.messages.last().unwrap();
        let text = rb_client::view::search::collect_search_text(last);
        assert!(
            text.contains("error: could not reconnect after 2 attempts"),
            "{text}"
        );
        assert!(text.contains("/reconnect"), "{text}");
        assert_eq!(runtime.snapshot.daemon.status, "offline");
        let notices = runtime
            .snapshot
            .transcript
            .messages
            .iter()
            .filter(|m| {
                rb_client::view::search::collect_search_text(m).contains("could not reconnect")
            })
            .count();
        assert_eq!(notices, 1, "the failure is announced once");

        // The daemon comes back. `/reconnect` picks it up.
        serve_link(lost.successor(TEST_BUILD), fake(TEST_BUILD, vec![]));
        runtime.reconnect_now().unwrap();
        assert!(runtime.reconnecting());
        settle(&mut runtime).await;
        assert!(runtime.link_connected());
    }

    #[tokio::test]
    async fn reconnect_now_does_nothing_while_connected_or_already_running() {
        let (_dir, mut runtime) = runtime_with_successor(TEST_BUILD, vec![]).await;
        runtime.reconnect_now().unwrap();
        assert!(!runtime.reconnecting());
        assert_eq!(runtime.snapshot.daemon.status, "already connected");

        runtime.begin_reconnect().unwrap();
        runtime.reconnect_now().unwrap();
        assert_eq!(runtime.snapshot.daemon.status, "already reconnecting");
    }

    /// The socket link: a reconnect starts the daemon through the launcher
    /// the client was given before it dials.
    #[tokio::test]
    async fn the_launcher_runs_before_each_attempt() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("d.sock");
        assert!(
            path.as_os_str().len() <= 107,
            "the socket path {} is too long for a Unix socket: set TMPDIR to a shorter directory",
            path.display()
        );
        let first = UnixListener::bind(&path).unwrap();
        let server = tokio::spawn(async move {
            // Welcome the client, then hang up.
            rb_client::testing::FakeConn::accept(&first, TEST_BUILD).await;
        });
        let mut client = DaemonClient::connect_quiet(&path).await.unwrap();
        server.await.unwrap();
        let launched = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let launcher: Launcher = {
            let launched = launched.clone();
            let path = path.clone();
            Arc::new(move || {
                let launched = launched.clone();
                let path = path.clone();
                Box::pin(async move {
                    launched.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let _ = std::fs::remove_file(&path);
                    std::mem::forget(serve(
                        UnixListener::bind(&path)?,
                        FakeDaemon {
                            holds_session: false,
                            replays: false,
                            version: TEST_BUILD.into(),
                            seen: Arc::default(),
                            messages: vec![],
                        },
                    ));
                    Ok::<(), anyhow::Error>(())
                })
            })
        };
        client.set_launcher(Some(launcher));
        let mut runtime = make_runtime_with_client(client);
        runtime.status.backoff = fast_backoff();
        runtime.snapshot.provider.current = Some("p".into());
        runtime.snapshot.model.current = Some("m".into());

        runtime.begin_reconnect().unwrap();
        settle(&mut runtime).await;
        assert!(runtime.link_connected());
        assert_eq!(launched.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// What a reconnect to a restarted daemon hands back: the session it
    /// reopened, and what waits in the queue the daemon kept.
    fn reopened(
        link: impl rb_client::link::DaemonLink + 'static,
        waiting: Vec<rb_ipc::QueuedInput>,
    ) -> Reattached {
        Reattached {
            client: Box::new(link),
            resync: rb_client::reconnect::testing::session_opened(&[]),
            rest: vec![ServerEvent::InputQueue {
                session_id: "s-1".into(),
                items: waiting,
            }],
            kind: ReattachKind::Reopened,
            daemon_version: Some(TEST_BUILD.into()),
        }
    }

    /// The turn a message waited behind died with the daemon, so no
    /// `TurnReady` will come. The daemon kept the message and starts none by
    /// itself: the TUI asks.
    #[tokio::test]
    async fn a_restarted_daemon_is_asked_to_run_the_queue_it_kept() {
        use rb_ipc::{Delivery, QueuedInput};
        let (link, mut daemon) = rb_client::link::memory_link(TEST_BUILD);
        let (mut runtime, _lost) = {
            let (client, lost) = test_client_disconnected().await;
            (make_runtime_with_client(client), lost)
        };
        runtime.surface.deferred_commands.push("/compact".into());
        let waiting = vec![QueuedInput {
            client_msg_id: "q1".into(),
            seq: 1,
            delivery: Delivery::Queue,
            text: "then this".into(),
            images: Vec::new(),
            from: "tui".into(),
        }];

        runtime
            .finish_reconnect(reopened(link, waiting))
            .await
            .unwrap();

        assert_eq!(runtime.snapshot.queue.len(), 1, "the list is shown again");
        let (_, request) = tokio::time::timeout(Duration::from_secs(1), daemon.next_request())
            .await
            .expect("a request")
            .expect("the daemon is up");
        assert!(
            matches!(request, ClientRequest::RunQueue { ref session_id } if session_id == "s-1")
        );
        assert_eq!(
            runtime.surface.deferred_commands,
            ["/compact"],
            "the command waits behind the message"
        );
    }

    #[tokio::test]
    async fn with_no_message_waiting_a_restarted_daemon_gets_the_deferred_command() {
        let (link, mut daemon) = rb_client::link::memory_link(TEST_BUILD);
        let (client, _lost) = test_client_disconnected().await;
        let mut runtime = make_runtime_with_client(client);
        super::super::tests::register_compact(&mut runtime).await;
        runtime.surface.deferred_commands.push("/compact".into());

        runtime
            .finish_reconnect(reopened(link, Vec::new()))
            .await
            .unwrap();

        let (_, request) = tokio::time::timeout(Duration::from_secs(1), daemon.next_request())
            .await
            .expect("a request")
            .expect("the daemon is up");
        assert!(matches!(
            request,
            ClientRequest::RunCommand { ref name, .. } if name == "compact"
        ));
        assert!(runtime.surface.deferred_commands.is_empty());
    }

    #[tokio::test]
    async fn restart_daemon_asks_for_shutdown_and_expects_the_drop() {
        use super::super::tests::test_client_with_capture;
        let (_dir, client, rx) = test_client_with_capture().await;
        let mut runtime = make_runtime_with_client(client);
        runtime.restart_daemon().await.unwrap();
        assert!(matches!(
            tokio::time::timeout(Duration::from_millis(200), rx)
                .await
                .unwrap()
                .unwrap(),
            ClientRequest::Shutdown
        ));
        assert!(runtime.status.restart_requested);
    }

    /// A draft in the box cannot be followed by a slash command, since the
    /// command would no longer start the box. The palette runs commands
    /// without touching the box, and both notices name it.
    #[tokio::test]
    async fn the_palette_runs_a_command_offline_and_keeps_the_draft() {
        let (_dir, mut runtime) = runtime_with_successor(TEST_BUILD, vec![]).await;
        runtime.surface.input.text = "half typed thought".into();
        runtime.surface.input.cursor = 4;
        runtime.begin_reconnect().unwrap();

        runtime
            .handle_input_action(InputAction::Submit)
            .await
            .unwrap();
        assert!(runtime.snapshot.daemon.status.contains("Ctrl-P"));

        runtime
            .dispatch_action(UiAction::CommandPalette)
            .await
            .unwrap();
        runtime.pump_ui_effects().await.unwrap();
        // A frame paints the picker's nodes in its window, which is what
        // makes the window the picker's host: the keys reach the picker only
        // once it is shown, as they always do between two frames of the
        // real loop.
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 30)).unwrap();
        terminal
            .draw(|frame| runtime.draw(frame).expect("draw ok"))
            .unwrap();
        for c in "reconnect".chars() {
            runtime
                .handle_key(crossterm::event::KeyEvent::new(
                    crossterm::event::KeyCode::Char(c),
                    crossterm::event::KeyModifiers::NONE,
                ))
                .await
                .unwrap();
        }
        runtime.expire_picker_pauses();
        let enter = crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Enter,
            crossterm::event::KeyModifiers::NONE,
        );
        runtime.handle_key(enter).await.unwrap();
        // Still reconnecting: the command ran (it reports the state) and the
        // draft stands.
        assert_eq!(runtime.snapshot.daemon.status, "already reconnecting");
        assert_eq!(runtime.surface.input.text, "half typed thought");
        assert_eq!(runtime.surface.input.cursor, 4);
        runtime.pump_ui_effects().await.unwrap();
        assert_eq!(
            runtime.lua_ui.windows.wins.len(),
            0,
            "the palette window closed with its picker"
        );
    }

    #[tokio::test]
    async fn slash_commands_still_run_offline() {
        let (_dir, mut runtime) = runtime_with_successor(TEST_BUILD, vec![]).await;
        runtime.begin_reconnect().unwrap();
        runtime.surface.input.text = "/theme".into();
        runtime
            .handle_input_action(InputAction::Submit)
            .await
            .unwrap();
        assert!(runtime.surface.input.text.is_empty());
    }
}
