use super::*;

#[cfg(test)]
mod latency_probe;

/// Combine a burst without waiting for another tick. Peek with the event
/// loop's waker so an empty crossterm queue still wakes us on the next key.
async fn queued_wheel_ticks<S>(
    events: &mut futures_util::stream::Peekable<S>,
    mouse: crossterm::event::MouseEvent,
) -> u16
where
    S: futures_util::Stream<Item = std::io::Result<Event>> + Unpin,
{
    use std::{pin::Pin, task::Poll};
    std::future::poll_fn(|cx| {
        let mut extra = 0;
        while extra < 15
            && matches!(
                Pin::new(&mut *events).poll_peek(cx),
                Poll::Ready(Some(Ok(Event::Mouse(next)))) if *next == mouse
            )
        {
            let _ = events.poll_next_unpin(cx);
            extra += 1;
        }
        Poll::Ready(extra)
    })
    .await
}

/// Lets an effect queued while a frame drew earn one more frame at once, and
/// no second one in a row. A render that queues a changing effect at every
/// frame would otherwise keep the loop from ever reaching `select!`, so no key
/// would be read. The frames after the first wait for the redraw pace
/// (`rb.opt.ui.timing.redraw_pace_ms`) instead.
#[derive(Default)]
struct DrawChain {
    chained: bool,
}

impl DrawChain {
    /// A frame is about to draw. True when the one before asked for it.
    fn begin_frame(&mut self) -> bool {
        std::mem::take(&mut self.chained)
    }

    /// The frame queued an effect that changed something. True when the loop
    /// may draw again without waiting for input.
    fn redraw_at_once(&mut self, frame_was_chained: bool) -> bool {
        self.chained = !frame_was_chained;
        self.chained
    }
}

/// Signals whose default action kills the process. The loop takes them as a
/// request to quit: dying on one would skip the teardown and leave raw mode,
/// the alternate screen, mouse reporting and bracketed paste switched on in
/// the user's shell. SIGHUP is left alone, since it means the terminal is
/// gone and there is nothing to hand back.
struct ExitSignals(Vec<(&'static str, tokio::signal::unix::Signal)>);

impl ExitSignals {
    fn listen() -> Self {
        use tokio::signal::unix::{SignalKind, signal};
        let kinds = [
            ("SIGINT", SignalKind::interrupt()),
            ("SIGTERM", SignalKind::terminate()),
        ];
        Self(
            kinds
                .into_iter()
                .filter_map(|(name, kind)| Some((name, signal(kind).ok()?)))
                .collect(),
        )
    }

    /// The name of the next signal to arrive. Pends forever when none could
    /// be listened for.
    async fn recv(&mut self) -> &'static str {
        use std::task::Poll;
        std::future::poll_fn(|cx| {
            for (name, signal) in &mut self.0 {
                if let Poll::Ready(Some(())) = signal.poll_recv(cx) {
                    return Poll::Ready(*name);
                }
            }
            Poll::Pending
        })
        .await
    }
}

/// Where `--dangerous` goes at startup. With the `--resume` picker open the
/// session made now is a placeholder the user leaves at once: the flag waits
/// for the first session picked instead.
#[derive(Debug, PartialEq, Eq)]
struct LaunchFlag {
    /// The session opened now starts in `dangerous` and is unlocked.
    start: bool,
    /// The first session picked from the startup picker does.
    pending: bool,
}

impl LaunchFlag {
    fn of(dangerous: bool, pick: bool) -> Self {
        Self {
            start: dangerous && !pick,
            pending: dangerous && pick,
        }
    }
}

/// What `--resume` asks for. With no id, one saved session for this
/// directory is the one to resume and several are a choice for the picker:
/// the answer is then a fresh session with the picker opened on top. Returns
/// the session to resume and whether to open the picker.
async fn resume_choice(
    client: &dyn DaemonLink,
    resume: Option<String>,
) -> Result<(Option<String>, bool)> {
    let Some(target) = resume else {
        return Ok((None, false));
    };
    // UUIDs are reserved for IDs. Re-exec and the copyable exit command
    // must work even when the index is unavailable.
    if uuid::Uuid::try_parse(&target).is_ok() {
        return Ok((Some(target), false));
    }
    let directory = target.is_empty().then(|| {
        std::env::current_dir()
            .unwrap_or_else(|_| std::path::PathBuf::from("."))
            .to_string_lossy()
            .into_owned()
    });
    let events = client
        .request(ClientRequest::ListSessions {
            directory,
            text: None,
            updated_from: None,
            updated_to: None,
        })
        .await?;
    let sessions = events
        .into_iter()
        .find_map(|event| match event {
            ServerEvent::SessionList { sessions } => Some(sessions),
            _ => None,
        })
        .ok_or_else(|| anyhow!("the daemon returned no session list"))?;
    if target.is_empty() {
        return Ok(if sessions.len() > 1 {
            (None, true)
        } else {
            (Some(target), false)
        });
    }
    let resolved = rb_client::resolve_resume(sessions, &target)?;
    Ok((Some(resolved.map_or(target, |s| s.id)), false))
}

/// The daemon accepts alphanumerics, underscores and hyphens in IDs.
/// A leading dash needs the equals form to keep clap from parsing a flag.
pub(super) fn resume_command(id: &str) -> String {
    let separator = if id.starts_with('-') { "=" } else { " " };
    let arg = if id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        id.to_owned()
    } else {
        format!("'{}'", id.replace('\'', "'\\''"))
    };
    format!("rustbucket --resume{separator}{arg}")
}

/// The request that opens the session the TUI starts on.
pub(super) fn open_session_request(
    resume: Option<String>,
    provider: String,
    model: String,
    add_dirs: Vec<String>,
    plugin_dirs: Vec<String>,
    self_dev: bool,
    dangerous: bool,
) -> ClientRequest {
    let cwd = std::env::current_dir()
        .unwrap_or_else(|_| std::path::PathBuf::from("."))
        .to_string_lossy()
        .to_string();
    ClientRequest::OpenSession {
        resume,
        provider,
        model,
        cwd,
        add_dirs,
        plugin_dirs,
        trust_workspace: false,
        grants: Vec::new(),
        session_id: None,
        selection_override: None,
        self_dev,
        dangerous,
        unlock: false,
    }
}

/// Send `request`, an `OpenSession`. The reply is read by
/// [`TuiRuntime::await_session_opened`].
/// The top-level session `target` belongs to, and the child agent it names,
/// if it names one. An id the daemon cannot place is attached as it is, and
/// the attach says why it is refused.
pub(super) async fn resolve_attach_target(
    client: &dyn DaemonLink,
    target: String,
) -> (String, Option<String>) {
    let Ok(reply) = client
        .request(ClientRequest::ResolveSession {
            session_id: target.clone(),
        })
        .await
    else {
        return (target, None);
    };
    reply
        .into_iter()
        .find_map(|event| match event {
            ServerEvent::SessionResolved { root, child, .. } => Some((root, child)),
            _ => None,
        })
        .unwrap_or((target, None))
}

async fn send_open_session(client: &dyn DaemonLink, request: ClientRequest) -> Result<()> {
    client.send(request).await?;
    tracing::info!("session open request sent");
    Ok(())
}

/// Close the new session a failed start asked for, once the daemon has
/// opened it. Bounded: the start is failing already.
async fn close_opened_session(client: &dyn DaemonLink) {
    let close = async {
        let session_id = loop {
            match client.next_event().await? {
                ServerEvent::SessionOpened { session_id, .. } => break session_id,
                ServerEvent::Error { .. } => return None,
                _ => {}
            }
        };
        client
            .request(ClientRequest::CloseSession { session_id })
            .await
            .ok()
    };
    if tokio::time::timeout(Duration::from_secs(2), close)
        .await
        .is_err()
    {
        tracing::warn!("the session a failed start opened was not closed in time");
    }
}

impl TuiRuntime {
    /// Build the runtime, open a session, then enter the alternate screen.
    pub async fn start(args: TuiStartArgs, client: Box<dyn DaemonLink>) -> Result<()> {
        // The session request needs nothing from the UI VM, so a new session
        // is asked for first and the daemon opens it while the VM builds: the
        // two took 11 and 15 ms of a 29 ms warm start one after the other. If
        // the VM fails, that session is closed again. A resumed session waits
        // for the VM: opening one changes it (its open tool calls are marked
        // interrupted, its pending approvals voided) and another client may
        // have it open, so a start that fails must not have opened it.
        let (resume, pick) = if args.resume.as_deref() == Some("") {
            resume_choice(client.as_ref(), args.resume.clone()).await?
        } else {
            (args.resume.clone(), false)
        };
        let opened_early = resume.is_none();
        let launch = LaunchFlag::of(args.dangerous, pick);
        let mut open_request = Some(open_session_request(
            resume,
            args.provider.clone(),
            args.model.clone(),
            args.add_dirs,
            args.plugin_dirs.clone(),
            args.self_dev,
            launch.start,
        ));
        if opened_early && let Some(request) = open_request.take() {
            send_open_session(client.as_ref(), request).await?;
        }

        // --- build Lua host (startup error path) ---
        // The first UI is built from the plugins every client gets, which the
        // handshake carries. A daemon that sent none leaves the plugins this
        // binary embeds.
        let plugin_sources = UiPluginSources {
            bundle: args.bundle,
            config_dir: args.config_dir.clone(),
        };
        let (ui_plugins, mut load_problems, ui_build) =
            initial_ui_set(&plugin_sources, client.as_ref());
        let lua_started = Instant::now();
        let loaded = match build_lua_host_with(&args.config_dir, &ui_plugins, &ui_build) {
            Ok(loaded) => {
                tracing::debug!(elapsed = ?lua_started.elapsed(), "ui lua host built");
                loaded
            }
            Err(e) => {
                if opened_early {
                    close_opened_session(client.as_ref()).await;
                }
                restore_terminal_safely();
                eprintln!("rustbucket: UI config failed: {e}");
                return Err(e);
            }
        };
        load_problems.extend(loaded.problems.iter().cloned());
        let stamp = loaded.stamp;
        let lua = loaded.host;
        let mut diagnostics = UiDiagnostics::default();
        report_load_problems(&mut diagnostics, &load_problems);

        // Sweep the temp dir for dictation WAVs orphaned by dead processes
        // (crashes / hard kills leave the `kill_on_drop` backstop no chance to
        // run). Fail-soft; only files matching our exact pid-tagged pattern
        // whose pid is no longer alive are touched. The sweep runs off the
        // startup path.
        crate::dictation::sweep_orphan_wavs_in_temp();

        // Dictation pipeline channel: one persistent pair for the runtime's
        // lifetime. Background tasks clone `dictation_tx`; the loop polls
        // `dictation_rx`. Idle => nothing is sent => the branch inertly awaits.
        let (dictation_tx, dictation_rx) = tokio::sync::mpsc::unbounded_channel();

        let mut rt = TuiRuntime {
            diagrams: Default::default(),
            client,
            dictation_rx,
            dictation_tx,
            dictation_capture: None,
            dictation_capture_deadline: None,
            dictation_pipeline: None,
            dictation_refine: None,
            dictation_hold_since: None,
            dictation_hold_last_press: None,
            dictation_hold_repeating: false,
            pending_editor: None,
            clipboard_images: std::sync::Arc::new(clipboard::SystemClipboard),
            leave: Default::default(),
            snapshot: CachedSnapshot::default(),
            surface: SurfaceState {
                parent_draft: None,
                child_histories: Default::default(),
                input: InputState::default(),
                focus: None,
                mode: "insert".to_string(),
                mode_before_approval: None,
                approval_expanded: false,
                approval_details: false,
                approval_feedback: None,
                approval_text: Default::default(),
                approval_grant: Default::default(),
                approval_quiet: Default::default(),
                approval_reviewable: None,
                approval_fallback: false,
                approval_rect: ratatui::layout::Rect::default(),
                approval_card_shown: None,
                approval_card_key: 0,
                approval_card_declined: None,
                parent_approval_ids: Vec::new(),
                staged_approvals: Default::default(),
                scroll_offsets: BTreeMap::new(),
                panel_state: BTreeMap::new(),
                transcript_selection: None,
                transcript_mouse_area: None,
                transcript_jump_hint: None,
                modal_stack: Vec::new(),
                recap: Default::default(),
                waiting_since: None,
                transcript_scroll: None,
                transcript_scroll_at: None,
                abandoned_open: None,
                autocomplete_selected: 0,
                autocomplete_moved_for: None,
                autocomplete_dismissed: None,
                autocomplete_rev: 0,
                autocomplete_open: false,
                hidden_panels: default_hidden_panels(&lua),
                code_block_selection: None,
                transcript_cursor: None,
                pending_cursor_visibility: None,
                folds: std::collections::HashMap::new(),
                thinking_flipped: false,
                deferred_commands: Vec::new(),
                pulling_back: Vec::new(),
                pending_submissions: Vec::new(),
                attachments: Vec::new(),
                search_nav: Default::default(),
                search_input: String::new(),
                search_query: None,
                search_matches: Vec::new(),
                current_match_idx: None,
                turns: Default::default(),
                question: Default::default(),
                inspection: None,
            },
            diagnostics,
            lua,
            config_dir: args.config_dir.clone(),
            plugin_sources,
            ui_plugins,
            ui_build,
            plugin_dirs: args.plugin_dirs.clone(),
            unlock: launch.start,
            launch_wait: if launch.pending {
                LaunchWait::Picker(None)
            } else {
                LaunchWait::None
            },
            render_cache: PanelRenderCache::new(),
            search_cache: Default::default(),
            last_frame_timing: FrameDrawTiming::default(),
            playback: None,
            key_buf: KeyBuffer::new(),
            cancel_deadline: None,
            interrupt_transition: None,
            start_instant: Instant::now(),
            arg_fetch_requested: std::collections::HashSet::new(),
            skills_list_requested: false,
            mode_list_requested: None,
            next_mode_picker_id: 0,
            status: status::StatusState::new(args.build_id),
            lua_ui: lua_ui::LuaUi::new().set_stamp(stamp),
            mention: mention_complete::MentionCompleter::new(),
        };
        for problem in &load_problems {
            rt.lua_ui
                .queue_startup_notice(lua_ui::HostNotice::load_problem(problem));
        }

        tracing::info!(
            resuming = args.resume.is_some(),
            provider = %args.provider,
            model = %args.model,
            "tui runtime starting"
        );

        let view = args.resume_view;
        if let Some(view) = &view
            && view.live
            && args.resume.as_deref() == Some(&view.session_id)
        {
            // Reopening a running record would void pending approvals and
            // retire monitors. Subscribe to the live session held for us.
            rt.resume_live(view).await?;
        } else {
            if let Some(mut request) = open_request.take() {
                if let ClientRequest::OpenSession { resume, .. } = &mut request
                    && resume.as_ref().is_some_and(|s| !s.is_empty())
                    && view.is_none()
                {
                    *resume = resume_choice(rt.client.as_ref(), resume.take()).await?.0;
                }
                send_open_session(rt.client.as_ref(), request).await?;
            }
            rt.await_session_opened().await?;
        }
        rt.sync_ui_plugins()?;
        rt.snapshot.connection = rt.connected_view();
        rt.announce_build_mismatch();
        // A client of another build started this one after an update: its
        // view comes back.
        if let Some(view) = view {
            rt.apply_resume_view(view);
        }
        if pick {
            rt.lua.open_builtin_picker("session")?;
        }

        rt.probe_graphics().await;
        let terminal = terminal::enter(rt.mouse_wanted());

        let result = rt.run_loop(terminal).await;

        terminal::restore();
        rt.report_detached();

        if let Err(ref e) = result {
            tracing::error!(error = %e, "tui runtime exited with error");
            eprintln!("\nerror: {e}");
            eprintln!();
        }

        // The session on show when the loop ended, not the one it started
        // with: the user may have switched through the picker or `/new`.
        if result.is_ok()
            && let Some(sid) = rt.snapshot.session_id.clone()
        {
            // Not `println!`: it panics when stdout is gone, which is exactly
            // the state an exit on a signal can leave behind.
            use std::io::Write;
            let _ = writeln!(std::io::stdout(), "{}", resume_command(&sid));
        }

        result
    }

    /// Attach variant — connects to an existing session without creating one.
    pub async fn start_attach(
        client: Box<dyn DaemonLink>,
        session_id: String,
        from_seq: Option<u64>,
        config_dir: std::path::PathBuf,
        build_id: String,
        bundle: crate::lua::Bundle,
    ) -> Result<()> {
        let plugin_sources = UiPluginSources {
            bundle,
            config_dir: config_dir.clone(),
        };
        let (ui_plugins, mut load_problems, ui_build) =
            initial_ui_set(&plugin_sources, client.as_ref());
        let loaded = match build_lua_host_with(&config_dir, &ui_plugins, &ui_build) {
            Ok(loaded) => loaded,
            Err(e) => {
                restore_terminal_safely();
                eprintln!("rustbucket: UI config failed: {e}");
                return Err(e);
            }
        };
        load_problems.extend(loaded.problems.iter().cloned());
        let stamp = loaded.stamp;
        let lua = loaded.host;

        tracing::info!(session_id = %session_id, "tui attach starting");

        let snapshot = TuiSnapshot::default();
        let mut diagnostics = UiDiagnostics::default();
        report_load_problems(&mut diagnostics, &load_problems);

        // Startup orphan sweep (see `start`): drop dictation WAVs left by dead
        // processes, off the startup path.
        crate::dictation::sweep_orphan_wavs_in_temp();

        let (dictation_tx, dictation_rx) = tokio::sync::mpsc::unbounded_channel();

        let mut rt = TuiRuntime {
            diagrams: Default::default(),
            client,
            dictation_rx,
            dictation_tx,
            dictation_capture: None,
            dictation_capture_deadline: None,
            dictation_pipeline: None,
            dictation_refine: None,
            dictation_hold_since: None,
            dictation_hold_last_press: None,
            dictation_hold_repeating: false,
            pending_editor: None,
            clipboard_images: std::sync::Arc::new(clipboard::SystemClipboard),
            leave: Default::default(),
            snapshot: CachedSnapshot::new(snapshot),
            surface: SurfaceState {
                parent_draft: None,
                child_histories: Default::default(),
                input: InputState::default(),
                focus: None,
                mode: "insert".to_string(),
                mode_before_approval: None,
                approval_expanded: false,
                approval_details: false,
                approval_feedback: None,
                approval_text: Default::default(),
                approval_grant: Default::default(),
                approval_quiet: Default::default(),
                approval_reviewable: None,
                approval_fallback: false,
                approval_rect: ratatui::layout::Rect::default(),
                approval_card_shown: None,
                approval_card_key: 0,
                approval_card_declined: None,
                parent_approval_ids: Vec::new(),
                staged_approvals: Default::default(),
                scroll_offsets: BTreeMap::new(),
                panel_state: BTreeMap::new(),
                transcript_selection: None,
                transcript_mouse_area: None,
                transcript_jump_hint: None,
                modal_stack: Vec::new(),
                recap: Default::default(),
                waiting_since: None,
                transcript_scroll: None,
                transcript_scroll_at: None,
                abandoned_open: None,
                autocomplete_selected: 0,
                autocomplete_moved_for: None,
                autocomplete_dismissed: None,
                autocomplete_rev: 0,
                autocomplete_open: false,
                hidden_panels: default_hidden_panels(&lua),
                code_block_selection: None,
                transcript_cursor: None,
                pending_cursor_visibility: None,
                folds: std::collections::HashMap::new(),
                thinking_flipped: false,
                deferred_commands: Vec::new(),
                pulling_back: Vec::new(),
                pending_submissions: Vec::new(),
                attachments: Vec::new(),
                search_nav: Default::default(),
                search_input: String::new(),
                search_query: None,
                search_matches: Vec::new(),
                current_match_idx: None,
                turns: Default::default(),
                question: Default::default(),
                inspection: None,
            },
            diagnostics,
            lua,
            config_dir,
            plugin_sources,
            ui_plugins,
            ui_build,
            // An attach joins a session that is already open.
            plugin_dirs: Vec::new(),
            unlock: false,
            launch_wait: Default::default(),
            render_cache: PanelRenderCache::new(),
            search_cache: Default::default(),
            last_frame_timing: FrameDrawTiming::default(),
            playback: None,
            key_buf: KeyBuffer::new(),
            cancel_deadline: None,
            interrupt_transition: None,
            start_instant: Instant::now(),
            arg_fetch_requested: std::collections::HashSet::new(),
            skills_list_requested: false,
            mode_list_requested: None,
            next_mode_picker_id: 0,
            status: status::StatusState::new(build_id),
            lua_ui: lua_ui::LuaUi::new().set_stamp(stamp),
            mention: mention_complete::MentionCompleter::new(),
        };
        for problem in &load_problems {
            rt.lua_ui
                .queue_startup_notice(lua_ui::HostNotice::load_problem(problem));
        }

        // A child agent's id names its session's tree, and the child's view
        // in it.
        let (session_id, focus) = resolve_attach_target(rt.client.as_ref(), session_id).await;
        rt.status.attach_focus = focus;
        rt.initialize_attach(session_id, from_seq).await?;

        // The session's plugins may differ from the ones every client gets.
        rt.sync_ui_plugins()?;
        rt.snapshot.connection = rt.connected_view();
        rt.announce_build_mismatch();

        // Seed input history from the attached session's transcript.
        rt.surface
            .input
            .history
            .load_from_transcript(&rt.snapshot.transcript.messages);

        rt.probe_graphics().await;
        let terminal = terminal::enter(rt.mouse_wanted());

        let result = rt.run_loop(terminal).await;

        terminal::restore();
        rt.report_detached();

        if let Err(ref e) = result {
            tracing::error!(error = %e, "attach tui exited with error");
            eprintln!("\nerror: {e}");
        }
        result
    }

    /// Say, on stderr, that another client detached this one. Not
    /// `eprintln!`: a closed stderr is no reason to panic on the way out.
    fn report_detached(&self) {
        if let Some((_, message)) = &self.status.detached {
            use std::io::Write;
            let _ = writeln!(std::io::stderr(), "{message}");
        }
    }

    /// Scope incoming replay immediately, without claiming metadata or ownership.
    /// Old daemons can deliver the replay while their metadata lookup is blocked.
    pub(super) async fn initialize_attach(
        &mut self,
        session_id: String,
        from_seq: Option<u64>,
    ) -> Result<()> {
        self.client
            .send(ClientRequest::Subscribe {
                session_id: session_id.clone(),
                from_seq,
            })
            .await?;
        self.snapshot.session_id = Some(session_id.clone());
        self.snapshot.daemon.status = format!("attaching to {session_id}");
        self.status.attaching = Some(session_id);
        Ok(())
    }

    pub(super) fn fail_attach(&mut self, reason: String) {
        self.status.attaching = None;
        self.status.attach_failed = true;
        self.snapshot = CachedSnapshot::default();
        self.snapshot.daemon.status = reason;
        self.surface.parent_approval_ids.clear();
        self.surface.staged_approvals.clear();
        self.surface.mode = "insert".into();
        self.surface.mode_before_approval = None;
        self.lua_ui.overlays.clear();
    }

    /// What `--resume` asks for. With no id, one saved session for this
    /// directory is the one to resume and several are a choice for the
    /// picker: the answer is then a fresh session with the picker opened on
    /// top. Returns the session to resume and whether to open the picker.
    #[cfg(test)]
    pub(super) async fn resume_choice(
        &mut self,
        resume: Option<String>,
    ) -> Result<(Option<String>, bool)> {
        resume_choice(self.client.as_ref(), resume).await
    }

    /// Read the reply to the request [`send_open_session`] sent, up to the
    /// session it opened.
    pub(super) async fn await_session_opened(&mut self) -> Result<()> {
        loop {
            if let Some(event) = self.client.next_event().await {
                tracing::debug!(event = event.kind_name(), "received initial event");
                // The daemon refuses an open it cannot make (not for config:
                // a config error never refuses) with an error: the start
                // ends and prints it, as there is no session to show it in.
                if let ServerEvent::Error { message, .. } = &event {
                    return Err(anyhow!("{message}"));
                }
                let _ = reduce_server_event(&mut self.snapshot, &mut self.diagnostics, event);
                if self.snapshot.session_id.is_some() {
                    break;
                }
                if self.snapshot.daemon.status.starts_with("error:") {
                    return Err(anyhow!("{}", self.snapshot.daemon.status));
                }
            } else {
                return Err(anyhow!("daemon disconnected during session setup"));
            }
        }
        tracing::info!(session_id = ?self.snapshot.session_id, "session opened");

        // Seed input history from the transcript so --resume restores it.
        self.surface
            .input
            .history
            .load_from_transcript(&self.snapshot.transcript.messages);

        Ok(())
    }

    /// Whether `rb.ui.mouse` asks for mouse capture.
    pub(super) fn mouse_wanted(&self) -> bool {
        self.lua
            .registries
            .options
            .lock()
            .map(|options| options.mouse)
            .unwrap_or(true)
    }

    async fn run_loop(&mut self, mut terminal: DefaultTerminal) -> Result<()> {
        #[cfg(test)]
        let mut latency_probe = latency_probe::Probe::active();
        let mut events = EventStream::new().peekable();
        let mut exit_signals = ExitSignals::listen();

        // Dirty-redraw gate. Each `select!` wake repaints only when it changed
        // something visible; wakes that produce no visual change (key
        // release/repeat, unhandled input events) skip the frame. Start `true`
        // so the first iteration always paints. Under-drawing is the only real
        // regression risk, so branches set this whenever there's any doubt.
        let mut needs_redraw = true;
        self.playback = Some(playback::Playback::default());
        let mut next_stream_frame = Instant::now();
        let mut pending_delta = false;
        let mut stale_tick = tokio::time::interval(STALE_CHECK_EVERY);
        stale_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        stale_tick.reset();
        // Startup timing reads the log for when the first frame went out.
        let mut first_frame = true;
        let mut draw_chain = DrawChain::default();

        // The handlers of `rb.ui.on("ui.ready")` hear that the UI runs.
        self.begin_lua_ui();

        loop {
            // An editor a key asked for. It reads the terminal itself, so the
            // event stream is dropped while it runs, and the whole screen is
            // painted again afterwards.
            if let Some(job) = self.pending_editor.take() {
                drop(events);
                self.run_editor_job(job, &mut terminal).await;
                self.diagrams.refresh_images(true);
                events = EventStream::new().peekable();
                needs_redraw = true;
            }

            // What the runtime changed since the last pass, and what Lua asked
            // for while it ran (a toast, a modal, text for the input box).
            self.observe_lua_events();
            match self.pump_ui_effects().await {
                Ok(pumped) => {
                    needs_redraw |= pumped.changed;
                    if pumped.control == LoopControl::Exit {
                        break;
                    }
                }
                Err(e) => {
                    tracing::warn!(error = %e, "ui effects failed");
                    needs_redraw = true;
                }
            }

            // What a handler asked of a plugin's daemon half goes out now.
            self.pump_plugin_requests().await;

            let after_chain = draw_chain.begin_frame();
            let now = Instant::now();
            if needs_redraw || (pending_delta && now >= next_stream_frame) {
                next_stream_frame = now + playback::FRAME;
                pending_delta = false;
                // `init.lua` and `/mouse` only set the option;
                // this is where the terminal follows it.
                terminal::set_mouse_capture(self.mouse_wanted());
                let bounds = terminal
                    .draw(|frame| {
                        // Errors from draw are logged but do not abort the loop.
                        if let Err(e) = self.draw(frame) {
                            #[cfg(test)]
                            if let Some(probe) = latency_probe.as_mut() {
                                probe.errors += 1;
                            }
                            tracing::warn!(error = %e, "draw error");
                        }
                        self.diagrams.reserve(frame);
                    })?
                    .area;
                self.diagrams.present(terminal.backend_mut(), bounds)?;
                // The cursor style the frame named (`rb.opt.ui.input.cursor`),
                // sent only when it changed. The draw itself never writes.
                terminal::set_cursor_style(super::inspection::frame_cursor_style());
                #[cfg(test)]
                if let Some(probe) = latency_probe.as_mut()
                    && probe.flushed(self)?
                {
                    break;
                }
                needs_redraw = false;
                if first_frame {
                    first_frame = false;
                    tracing::info!("first frame drawn");
                }
                // A panel that called `rb.ui.notify` while it drew.
                if !self.lua.registries.effects.is_empty() {
                    match self.pump_ui_effects().await {
                        Ok(pumped) if pumped.changed => {
                            needs_redraw = true;
                            if draw_chain.redraw_at_once(after_chain) {
                                continue;
                            }
                        }
                        Ok(_) => {}
                        Err(e) => tracing::warn!(error = %e, "ui effects failed"),
                    }
                }
            }

            // Spinner tick when waiting for first token.
            let spinner_tick = self.surface.waiting_since.is_some();
            let deadline_instant = self.cancel_deadline;
            // Hold-to-talk silence gap: once the hold-key repeat stream has been
            // quiet past the deadline, the key was released and the gesture
            // resolves. The window is long before the first repeat (to outlast
            // the initial key-repeat delay) and short once repeats are flowing.
            let hold_gap = if self.dictation_hold_repeating {
                DICTATION_HOLD_REPEAT_GAP
            } else {
                DICTATION_HOLD_INITIAL_GAP
            };
            let hold_deadline = self.dictation_hold_last_press.map(|t| t + hold_gap);
            // Recording-length cap: ffmpeg exits on its own at `-t max_seconds`;
            // when this (cap + grace) deadline fires, finalize the WAV and hand
            // it to STT so the Recording phase can't wedge.
            let capture_deadline = self.dictation_capture_deadline;

            // Cursor blink tick: while streaming content is on screen,
            // wake at the next blink-period wall-clock boundary so the cursor
            // visibility (computed in `draw()` from the same anchor)
            // toggles in lockstep — even when no model deltas are
            // arriving to drive a redraw on their own.
            let timing = self.timing();
            let spinner_interval = self.spinner_interval();
            let mention_wake = self.mention.wake();
            let blink_period = timing.cursor_blink;
            let blink_tick = blink_period.is_some() && self.is_cursor_visible();
            let link_up = self.link_connected();
            let reconnecting = self.reconnecting();
            let recap_due = self.surface.recap.deadline();
            let stream_due = self
                .playback
                .as_ref()
                .and_then(|p| p.next())
                .into_iter()
                .chain(pending_delta.then_some(next_stream_frame))
                .min();
            let settle = self.diagrams.settle_at;
            let ui_wake = self
                .lua_ui
                .next_wake()
                .into_iter()
                .chain(recap_due)
                .chain(settle)
                .chain(stream_due)
                .min();
            let request_deadline = self.lua.plugin_request_deadline();
            let blink_sleep = if let Some(period) = blink_period.filter(|_| blink_tick) {
                let period = (period.as_millis() as u64).max(1);
                let ms = self.start_instant.elapsed().as_millis() as u64;
                Duration::from_millis(period - (ms % period))
            } else {
                Duration::from_millis(0)
            };

            let pixels_ready = self.diagrams.ready();
            let ready = self.lua.diagrams.lock().unwrap().ready.clone();
            tokio::select! {
                _ = ready.notified() => { needs_redraw=true; }
                _ = pixels_ready.notified() => { needs_redraw=true; }
                // Slow check that the files the UI was built from are still
                // the files on disk: stat calls, nothing more.
                _ = stale_tick.tick() => {
                    if self.check_config_stale() {
                        needs_redraw = true;
                    }
                }
                signal = exit_signals.recv() => {
                    tracing::info!(signal, "exit signal received; leaving the tui");
                    break;
                }
                // A frame that queued an effect again: paced, so input still
                // gets its turn.
                _ = tokio::time::sleep(timing.redraw_pace), if needs_redraw => {
                    continue;
                }
                _ = tokio::time::sleep(spinner_interval), if spinner_tick => {
                    // Spinner animation frame: the one clock advances and the
                    // next draw reads `state.ui.spinner`.
                    needs_redraw = true;
                    continue;
                }
                // A toast that ran out, or a picker whose pause is over.
                _ = async move {
                    match ui_wake {
                        Some(t) => {
                            tokio::time::sleep_until(tokio::time::Instant::from_std(t)).await
                        }
                        None => std::future::pending::<()>().await,
                    }
                }, if ui_wake.is_some() => {
                    needs_redraw |= self.tick_lua_ui();
                    needs_redraw |= recap_due.is_some_and(|t| Instant::now() >= t);
                    needs_redraw |= settle.is_some_and(|t| Instant::now() >= t);
                    needs_redraw |= stream_due.is_some_and(|t| Instant::now() >= t);
                    continue;
                }
                // A scan of the working directory finished: the popup may
                // list files it did not have.
                _ = mention_wake.notified() => {
                    needs_redraw = true;
                    continue;
                }
                _ = tokio::time::sleep(blink_sleep), if blink_tick => {
                    // Cursor blink toggles at the period boundary.
                    needs_redraw = true;
                    continue;
                }
                // Dictation indicator animation: while a pipeline phase is
                // active, wake at the spinner clock's pace to advance its
                // frame (computed in draw() from the clock's anchor). Idle =>
                // no tick => no busy redraw.
                _ = tokio::time::sleep(spinner_interval), if self.dictation_active() => {
                    needs_redraw = true;
                    continue;
                }
                // A plugin request the daemon never answered: the pump at the
                // top of the loop fails it.
                _ = async move {
                    match request_deadline {
                        Some(t) => {
                            tokio::time::sleep_until(tokio::time::Instant::from_std(t)).await
                        }
                        None => std::future::pending::<()>().await,
                    }
                }, if request_deadline.is_some() => {
                    needs_redraw = true;
                    continue;
                }
                // Hold-to-talk: the key-repeat stream went silent past the gap
                // deadline => the key was released. Resolve the gesture.
                _ = async move {
                    match hold_deadline {
                        Some(t) => {
                            tokio::time::sleep_until(tokio::time::Instant::from_std(t)).await
                        }
                        None => std::future::pending::<()>().await,
                    }
                }, if hold_deadline.is_some() => {
                    if let Err(e) = self.resolve_dictation_hold().await {
                        tracing::warn!(error = %e, "dictation hold resolve failed");
                    }
                    // Resolving the gesture changes dictation phase/indicator.
                    needs_redraw = true;
                    continue;
                }
                // Recording hit the max_seconds cap: ffmpeg has already stopped
                // itself (`-t`), so stop + transcribe what was captured.
                _ = async move {
                    match capture_deadline {
                        Some(t) => {
                            tokio::time::sleep_until(tokio::time::Instant::from_std(t)).await
                        }
                        None => std::future::pending::<()>().await,
                    }
                }, if capture_deadline.is_some() => {
                    if let Err(e) = self.resolve_dictation_capture_deadline().await {
                        tracing::warn!(error = %e, "dictation max-duration resolve failed");
                    }
                    // Recording finalized => phase/indicator changed.
                    needs_redraw = true;
                    continue;
                }
                _ = tokio::time::sleep_until(
                    tokio::time::Instant::from_std(
                        deadline_instant.unwrap_or_else(Instant::now)
                    )
                ), if deadline_instant.is_some() => {
                    if self.cancel_deadline.map(|d| Instant::now() >= d).unwrap_or(false) {
                        self.cancel_deadline = None;
                        self.snapshot.daemon.status = "ready".to_string();
                    }
                    // Status line may have reset to "ready".
                    needs_redraw = true;
                    continue;
                }
                maybe_event = events.next() => {
                    match maybe_event {
                        Some(Ok(Event::Key(key))) => {
                            #[cfg(test)]
                            if let Some(probe) = latency_probe.as_mut() {
                                probe.dequeued(self, key)?;
                            }
                            // Hold-to-talk needs Press AND Release, so it runs
                            // before the press-only filter below.
                            if self.maybe_handle_dictation_hold(key).await? {
                                // A hold gesture may have started/updated the
                                // recording indicator.
                                needs_redraw = true;
                                continue;
                            }
                            if key.kind != KeyEventKind::Press {
                                // Release/repeat with no hold gesture: nothing
                                // on screen changed, so skip the redraw.
                                continue;
                            }
                            match self.handle_key(key).await {
                                Ok(LoopControl::Exit) => break,
                                Ok(LoopControl::Continue) => {
                                    needs_redraw = true;
                                }
                                Err(e) => {
                                    #[cfg(test)]
                                    if let Some(probe) = latency_probe.as_mut() {
                                        probe.errors += 1;
                                    }
                                    tracing::warn!(error = %e, "key handler error");
                                    needs_redraw = true;
                                }
                            }
                        }
                        Some(Ok(Event::Paste(text))) => {
                            if let Err(e) = self.handle_paste(&text).await {
                                tracing::warn!(error = %e, "paste handler error");
                            }
                            needs_redraw = true;
                        }
                        Some(Ok(Event::Mouse(m))) => {
                            if m.kind != crossterm::event::MouseEventKind::Moved {
                                needs_redraw |= self.surface.recap.activity(Instant::now());
                            }
                            let repeats = queued_wheel_ticks(&mut events, m);
                            match self.handle_mouse_burst(m, repeats).await {
                                Ok(consumed) => needs_redraw |= consumed,
                                Err(e) => {
                                    tracing::warn!(error = %e, "mouse handler error");
                                    needs_redraw = true;
                                }
                            }
                            if self.lua_ui.exit {
                                break;
                            }
                        }
                        Some(Ok(Event::Resize(width, height))) => {
                            // Geometry changed: repaint against the new size.
                            self.diagrams.refresh_images(false);
                            self.terminal_resized(width, height);
                            needs_redraw = true;
                        }
                        Some(Ok(Event::FocusGained)) => {
                            // tmux can attach a differently sized client while
                            // this pane is unfocused. Remeasure even without images.
                            self.diagrams.refresh_images(false);
                            self.terminal_focus(true).await;
                            needs_redraw = true;
                        }
                        Some(Ok(Event::FocusLost)) => self.terminal_focus(false).await,
                        Some(Err(e)) => {
                            tracing::warn!(error = %e, "crossterm event error");
                        }
                        None => {}
                    }
                }
                // The answer to the request for earlier messages.
                answer = super::earlier::answer(&mut self.lua_ui.earlier.reply),
                    if self.lua_ui.earlier.reply.is_some() => {
                    if let Err(e) = self.earlier_answered(answer).await {
                        tracing::warn!(error = %e, "earlier messages handler error");
                    }
                    needs_redraw = true;
                    continue;
                }
                maybe_server = self.client.next_event(), if link_up => {
                    if let Some(event) = maybe_server {
                        let mut deltas_only = playback::is_delta(&event);
                        let batch_started = Instant::now();
                        tracing::debug!(event = event.kind_name(), "server event");
                        #[cfg(test)]
                        if let Some(probe) = latency_probe.as_mut() {
                            probe.server_event(&event);
                        }
                        if let Err(e) = self.handle_server_event(event).await {
                            #[cfg(test)]
                            if let Some(probe) = latency_probe.as_mut() {
                                probe.errors += 1;
                            }
                            tracing::warn!(error = %e, "server event handler error");
                        }
                        // Keep order and yield to input and timers even when the
                        // server can fill the queue faster than we drain it.
                        for _ in 1..64 {
                            if batch_started.elapsed() >= Duration::from_millis(3) {
                                break;
                            }
                            let Some(next) = self.client.try_next_event().await else { break };
                            deltas_only &= playback::is_delta(&next);
                            tracing::trace!(event = next.kind_name(), "coalesced server event");
                            #[cfg(test)]
                            if let Some(probe) = latency_probe.as_mut() {
                                probe.server_event(&next);
                            }
                            if let Err(e) = self.handle_server_event(next).await {
                                #[cfg(test)]
                                if let Some(probe) = latency_probe.as_mut() {
                                    probe.errors += 1;
                                }
                                tracing::warn!(error = %e, "server event handler error");
                            }
                        }
                        // Only continuous output is paced. User input, requests
                        // for approval and the final message draw immediately.
                        pending_delta |= deltas_only;
                        needs_redraw |= !deltas_only;
                    } else {
                        tracing::warn!("daemon disconnected, reconnecting");
                        if let Err(e) = self.begin_reconnect() {
                            self.snapshot.daemon.status = "daemon disconnected".to_string();
                            tracing::warn!(error = %e, "cannot reconnect");
                            break;
                        }
                        needs_redraw = true;
                    }
                }
                update = status::next_update(&mut self.status.reconnect), if reconnecting => {
                    if let Err(e) = self.apply_reconnect_update(update).await {
                        tracing::warn!(error = %e, "reconnect update failed");
                    }
                    needs_redraw = true;
                }
                // Native dictation: pump pipeline events (phase changes, ready
                // text, errors) from the background task into the loop. The UI
                // inserts the final text at the cursor and never blocks.
                maybe_dictation = self.dictation_rx.recv() => {
                    if let Some(ev) = maybe_dictation {
                        if let Err(e) = self.handle_dictation_event(ev).await {
                            tracing::warn!(error = %e, "dictation event handler error");
                        }
                        // Pipeline phase/indicator or inserted text changed.
                        needs_redraw = true;
                    }
                }
            }
        }

        // The loop exited (quit or daemon disconnect): tear down any live
        // dictation work so no ffmpeg child or transcription task outlives
        // the TUI. (`kill_on_drop` on the ffmpeg child is the backstop for
        // paths that skip this, e.g. an error propagating out via `?`.)
        if let Some(pipeline) = self.dictation_pipeline.take() {
            pipeline.abort();
        }
        if let Some(capture) = self.take_dictation_capture() {
            capture.abort().await;
        }

        Ok(())
    }

    /// Make the UI the one the session on show asks for (architecture 7.2).
    ///
    /// The daemon reports the plugins of the session with `SessionOpened` and
    /// `AttachAccepted`, and the UI was built from the plugins every client
    /// gets or from another session's. An equal set of UI halves keeps the
    /// VM. A different one builds the VM again from scratch, as a start does,
    /// and the transcript view, the input buffer and the snapshot, which live
    /// outside Lua, stay as they are. Switching back to a session without the
    /// project's UI plugins builds it again.
    ///
    /// A VM that cannot be made ends the client with the error, as a start
    /// does: the old host never runs under the session it was not built for.
    pub(crate) fn sync_ui_plugins(&mut self) -> Result<()> {
        self.rebuild_ui_for_session_plugins()?;
        // An open or an attach is a moment to look: the files may have
        // changed since this client started.
        self.check_config_stale();
        // The VM may be a new one, and the session may have other payloads.
        self.sync_plugin_state();
        Ok(())
    }

    /// Make the UI the one this session asks for: its plugin set, its keys
    /// and its project's files. A switch, an open and an attach always build
    /// it, with what ran shown as diagnostics, so the UI always reflects the
    /// session on show. Only a VM that cannot be made at all fails, and that
    /// is an error for the caller.
    fn rebuild_ui_for_session_plugins(&mut self) -> Result<()> {
        if self.snapshot.plugin_set.is_empty() {
            return Ok(());
        }
        let (wanted, mut problems) = self.plugin_sources.resolve(&self.snapshot.plugin_set);
        let build = crate::lua::UiBuild {
            infos: self.snapshot.plugin_set.clone(),
            project: self.snapshot.project_config.clone(),
            authority: crate::lua::SetAuthority::Daemon,
        };
        if build.key(&wanted) == self.ui_build.key(&self.ui_plugins) {
            return Ok(());
        }
        let loaded = build_lua_host_with(&self.config_dir, &wanted, &build)
            .map_err(|e| anyhow!("UI config failed for the session: {e}"))?;
        let plugins = wanted;
        self.diagnostics.clear_kind(UiDiagnosticKind::ConfigLoad);
        problems.extend(loaded.problems.iter().cloned());
        self.replace_lua_host(loaded.host);
        // A fresh build is current: the marker comes down.
        self.diagnostics.clear_kind(UiDiagnosticKind::ConfigStale);
        self.lua_ui.take_stamp(loaded.stamp);
        self.ui_plugins = plugins;
        self.ui_build = build;
        self.render_cache = PanelRenderCache::new();
        tracing::info!("the session's plugins or project changed the UI: rebuilt");
        report_load_problems(&mut self.diagnostics, &problems);
        for problem in &problems {
            self.host_notice(super::lua_ui::HostNotice::load_problem(problem));
        }
        Ok(())
    }
}

/// How often the loop looks for a change in the files the UI was built from.
const STALE_CHECK_EVERY: Duration = Duration::from_secs(5);

/// The set the first UI is built from: the plugins every client gets, which
/// the handshake carries. A daemon that sent none leaves the plugins this
/// binary embeds, and the spec this VM evaluates decides which of them load.
fn initial_ui_set(
    sources: &UiPluginSources,
    client: &dyn DaemonLink,
) -> (
    Vec<crate::lua::UiPlugin>,
    Vec<crate::lua::UiLoadProblem>,
    crate::lua::UiBuild,
) {
    match client
        .handshake()
        .and_then(|handshake| handshake.plugins.as_ref())
    {
        Some(infos) => {
            let (plugins, problems) = sources.resolve(infos);
            let build = crate::lua::UiBuild {
                infos: infos.clone(),
                project: None,
                authority: crate::lua::SetAuthority::Daemon,
            };
            (plugins, problems, build)
        }
        None => (sources.bundled(), Vec::new(), Default::default()),
    }
}

/// Show what loading the UI's plugins found in the diagnostics.
pub(crate) fn report_load_problems(
    diagnostics: &mut UiDiagnostics,
    problems: &[crate::lua::UiLoadProblem],
) {
    for problem in problems {
        diagnostics.push(UiDiagnostic {
            kind: UiDiagnosticKind::ConfigLoad,
            severity: if problem.error {
                UiDiagnosticSeverity::Error
            } else {
                UiDiagnosticSeverity::Warning
            },
            message: match &problem.plugin {
                Some(plugin) => format!("plugin {plugin}: {}", problem.message),
                None => problem.message.clone(),
            },
            source: problem.file.clone(),
            registry_id: problem.plugin.clone(),
        });
    }
}

#[cfg(test)]
mod wheel_tests {
    use super::*;
    use crossterm::event::{MouseEvent, MouseEventKind};

    #[tokio::test]
    async fn wheel_bursts_stop_at_direction_changes_and_keys() {
        let up = MouseEvent {
            kind: MouseEventKind::ScrollUp,
            column: 10,
            row: 4,
            modifiers: KeyModifiers::NONE,
        };
        let down = MouseEvent {
            kind: MouseEventKind::ScrollDown,
            ..up
        };
        let key = Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        let mut events = futures_util::stream::iter([
            Ok(Event::Mouse(up)),
            Ok(Event::Mouse(up)),
            Ok(Event::Mouse(down)),
            Ok(key.clone()),
        ])
        .peekable();
        assert_eq!(queued_wheel_ticks(&mut events, up).await, 2);
        assert_eq!(events.next().await.unwrap().unwrap(), Event::Mouse(down));
        assert_eq!(queued_wheel_ticks(&mut events, down).await, 0);
        assert_eq!(events.next().await.unwrap().unwrap(), key);
    }
}

#[cfg(test)]
mod draw_chain_tests {
    use super::DrawChain;

    /// A render that queues a changing effect at every frame.
    #[test]
    fn a_render_that_queues_an_effect_every_frame_reaches_select_after_two_frames() {
        let mut chain = DrawChain::default();
        let mut frames = 0;
        loop {
            let chained = chain.begin_frame();
            frames += 1;
            assert!(frames <= 3, "the loop drew again and again without select");
            if !chain.redraw_at_once(chained) {
                break;
            }
        }
        assert_eq!(frames, 2, "one frame at once, then the loop waits");
    }

    #[test]
    fn a_wake_that_passed_through_select_earns_a_chained_frame_again() {
        let mut chain = DrawChain::default();
        let chained = chain.begin_frame();
        assert!(chain.redraw_at_once(chained));
        let chained = chain.begin_frame();
        assert!(!chain.redraw_at_once(chained));
        // Paced frame, input read, the next frame starts a new chain.
        let chained = chain.begin_frame();
        assert!(!chained);
    }
}

#[cfg(test)]
mod start_order_tests {
    use super::*;

    #[test]
    fn the_launch_flag_waits_for_the_pick_when_the_startup_picker_is_open() {
        let flag = |dangerous, pick| LaunchFlag::of(dangerous, pick);
        assert_eq!(
            flag(false, false),
            LaunchFlag {
                start: false,
                pending: false
            }
        );
        assert_eq!(
            flag(false, true),
            LaunchFlag {
                start: false,
                pending: false
            }
        );
        assert_eq!(
            flag(true, false),
            LaunchFlag {
                start: true,
                pending: false
            }
        );
        assert_eq!(
            flag(true, true),
            LaunchFlag {
                start: false,
                pending: true
            }
        );
    }
    use rb_client::link::memory_link;

    fn broken_ui_args(config_dir: &std::path::Path, resume: Option<String>) -> TuiStartArgs {
        // The UI VM cannot be made.
        super::super::helpers::FAIL_BUILD.with(|fail| fail.set(true));
        TuiStartArgs {
            resume,
            provider: "p".into(),
            model: "m".into(),
            config_dir: config_dir.to_path_buf(),
            add_dirs: Vec::new(),
            plugin_dirs: vec!["/plugins".into()],
            build_id: super::super::tests::TEST_BUILD.into(),
            bundle: crate::lua::test_support::sources(config_dir).bundle,
            self_dev: false,
            dangerous: false,
            resume_view: None,
        }
    }

    fn opened(session_id: &str) -> ServerEvent {
        ServerEvent::SessionOpened {
            earlier: 0,
            session_id: session_id.into(),
            messages: Vec::new(),
            permission_mode: "regular".into(),
            mode_stamp: None,
            usage_total: Default::default(),
            last_context_tokens: 0,
            session_cost: None,
            working_dir: None,
            provider: None,
            model: None,
            reasoning_effort: None,
            context_window: None,
            config_paths: Vec::new(),
            plugins: None,
            project: None,
        }
    }

    async fn failed_start(start: impl std::future::Future<Output = Result<()>>) -> anyhow::Error {
        let error = tokio::time::timeout(Duration::from_secs(20), start)
            .await
            .expect("the UI config error ends the start")
            .unwrap_err();
        assert!(error.to_string().contains("could not be made"), "{error:#}");
        error
    }

    /// The daemon opens a new session while the UI VM builds, so the request
    /// is out before the build. When the build fails, the start closes the
    /// session it asked for, so the daemon is left as it was.
    #[tokio::test]
    async fn a_new_session_is_asked_for_before_the_ui_vm_and_closed_if_the_vm_fails() {
        let config_dir = tempfile::tempdir().unwrap();
        let args = broken_ui_args(config_dir.path(), None);
        let (link, mut daemon) = memory_link(super::super::tests::TEST_BUILD);
        let daemon_side = tokio::spawn(async move {
            let (id, request) = daemon.next_request().await.expect("a request was sent");
            let ClientRequest::OpenSession {
                provider,
                model,
                plugin_dirs,
                ..
            } = request
            else {
                panic!("expected OpenSession, got {request:?}");
            };
            assert_eq!((provider.as_str(), model.as_str()), ("p", "m"));
            assert_eq!(plugin_dirs, vec!["/plugins".to_string()]);
            daemon.reply(id, vec![opened("s-new")]);
            let (id, request) = daemon.next_request().await.expect("the session is closed");
            daemon.reply(id, Vec::new());
            request
        });

        failed_start(TuiRuntime::start(args, Box::new(link))).await;
        let close = daemon_side.await.unwrap();
        assert!(
            matches!(&close, ClientRequest::CloseSession { session_id } if session_id == "s-new"),
            "{close:?}"
        );
    }

    /// Opening a session to resume changes it, so a start whose UI fails
    /// never asks for it.
    #[tokio::test]
    async fn a_resumed_session_is_not_opened_when_the_ui_vm_fails() {
        let config_dir = tempfile::tempdir().unwrap();
        let args = broken_ui_args(config_dir.path(), Some("s-old".into()));
        let (link, mut daemon) = memory_link(super::super::tests::TEST_BUILD);

        failed_start(TuiRuntime::start(args, Box::new(link))).await;
        assert!(daemon.next_request().await.is_none(), "nothing was sent");
    }

    /// A daemon that refuses an open it cannot make for a non-config reason
    /// (a session id that is taken, a store that will not open) ends the
    /// start with its message, where the start would otherwise wait for a
    /// session that never comes. A config error never refuses an open.
    #[tokio::test]
    async fn a_refused_open_ends_the_start_with_the_daemons_error() {
        let config_dir = tempfile::tempdir().unwrap();
        let mut args = broken_ui_args(config_dir.path(), None);
        super::super::helpers::FAIL_BUILD.with(|fail| fail.set(false));
        args.plugin_dirs = Vec::new();
        let (link, mut daemon) = memory_link(super::super::tests::TEST_BUILD);
        let daemon_side = tokio::spawn(async move {
            let (id, _) = daemon.next_request().await.expect("the open request");
            daemon.reply(
                id,
                vec![ServerEvent::Error {
                    message: "the session did not open: the session store could not be read".into(),
                    code: None,
                }],
            );
            daemon
        });
        let error = tokio::time::timeout(
            Duration::from_secs(20),
            TuiRuntime::start(args, Box::new(link)),
        )
        .await
        .expect("a refused open must not hang the start")
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("the session store could not be read"),
            "{error:#}"
        );
        drop(daemon_side.await.unwrap());
    }
}
