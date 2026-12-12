//! A runtime with no terminal and no daemon, for `rb.test.ui` (`lua-api.md`
//! 20.4). It is the runtime the user runs: the keys go through `handle_key`,
//! the commands through the input box, the events through
//! `handle_server_event`. The terminal is a buffer and the daemon answers
//! every request with no events, after noting it down.

use super::lifecycle::report_load_problems;
use super::*;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use rb_client::link::memory_link;
use std::sync::{Arc, Mutex};

pub(super) const BUILD: &str = "rb-test";

type Log = Arc<Mutex<Vec<serde_json::Value>>>;

/// A link that notes each request as it is sent, then hands it on. The note
/// is made before `send` returns, so a spec that reads `sent()` right after a
/// key sees the request, whatever the daemon's end has got to.
struct RecordingLink {
    inner: rb_client::link::MemoryLink,
    log: Log,
}

impl RecordingLink {
    fn note(&self, request: &ClientRequest) {
        if let Ok(value) = serde_json::to_value(request) {
            self.log
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(value);
        }
    }
}

#[async_trait::async_trait]
impl rb_client::link::DaemonLink for RecordingLink {
    async fn send(&self, request: ClientRequest) -> Result<()> {
        self.note(&request);
        self.inner.send(request).await
    }

    async fn request(&self, request: ClientRequest) -> Result<Vec<ServerEvent>> {
        self.note(&request);
        self.inner.request(request).await
    }

    async fn request_later(
        &self,
        request: ClientRequest,
    ) -> Result<rb_client::client::PendingReply> {
        self.note(&request);
        self.inner.request_later(request).await
    }

    async fn next_message(&self) -> Option<rb_client::client::Incoming> {
        self.inner.next_message().await
    }

    async fn next_event(&self) -> Option<ServerEvent> {
        self.inner.next_event().await
    }

    async fn try_next_event(&self) -> Option<ServerEvent> {
        self.inner.try_next_event().await
    }

    fn handshake(&self) -> Option<&rb_client::client::Handshake> {
        self.inner.handshake()
    }

    fn last_seq(&self, session_id: &str) -> Option<u64> {
        self.inner.last_seq(session_id)
    }

    fn reconnect(
        &self,
        resume: rb_client::reconnect::ResumeTarget,
        backoff: rb_client::reconnect::Backoff,
        max_attempts: u32,
        after_restart: bool,
        expected_build: Option<String>,
    ) -> rb_client::reconnect::ReconnectHandle {
        self.inner
            .reconnect(resume, backoff, max_attempts, after_restart, expected_build)
    }
}

/// No picture on the clipboard.
struct NoClipboard;

impl crate::clipboard::ClipboardImages for NoClipboard {
    fn read_image(&self) -> Result<Option<crate::clipboard::ClipboardImage>> {
        Ok(None)
    }
}

pub(crate) struct HeadlessUi {
    pub(super) rt: TuiRuntime,
    terminal: Terminal<TestBackend>,
    size: (u16, u16),
    instance_id: u64,
    frame_id: u64,
    action_id: u64,
    observation: super::inspection::DrawObservation,
    sent: Log,
    /// What `rb.ui.clipboard.copy` was asked to copy, oldest first.
    copied: Arc<Mutex<Vec<String>>>,
    /// The URLs `rb.ui.open_url` handed to the opener that passed its checks.
    opened: Arc<Mutex<Vec<String>>>,
    /// The daemon's end: answers each request with no events, a resume with
    /// the session opened.
    responder: tokio::task::JoinHandle<()>,
}

impl Drop for HeadlessUi {
    fn drop(&mut self) {
        self.responder.abort();
    }
}

impl HeadlessUi {
    /// Build the UI from `plugins`. `config_dir` is where a `init.lua` would
    /// be: the caller gives a directory that holds none, so the user's own
    /// file never reaches a spec. Must run on a tokio runtime, which the
    /// daemon's end of the link needs.
    ///
    /// The UI a spec or a test drives: the cold transcript build runs in one
    /// frame here (`rb.ui.history_slice_ms` defaults to no slicing; a UI that
    /// chose a slice of its own keeps it). The build is sliced by wall clock
    /// in the product, and a caller that renders once and reads what it drew
    /// — every spec — would race the slicer under load and read the loading
    /// placeholder instead of the content.
    pub(crate) fn new(
        plugins: Vec<UiPlugin>,
        bundle: crate::lua::Bundle,
        config_dir: std::path::PathBuf,
        size: (u16, u16),
    ) -> Result<Self> {
        let ui = Self::configured(plugins, bundle, config_dir, size, false, None)?;
        ui.rt.lua.eval_json(
            "rb.ui.history_slice_ms = rb.ui.history_slice_ms or math.huge; return true",
        )?;
        Ok(ui)
    }

    pub(super) fn configured(
        plugins: Vec<UiPlugin>,
        bundle: crate::lua::Bundle,
        config_dir: std::path::PathBuf,
        size: (u16, u16),
        read_only: bool,
        daemon: Option<Box<dyn DaemonLink>>,
    ) -> Result<Self> {
        Self::validate_size(size)?;
        // Before anything loads: no init file or plugin may reach the real
        // clipboard or a real browser.
        crate::clipboard::disable_host_effects();
        static NEXT_INSTANCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let loaded = if read_only {
            super::preview::build_host(&config_dir, &plugins)?
        } else {
            build_lua_host(&config_dir, &plugins)?
        };
        let sent: Log = Arc::default();
        let (link, responder): (Box<dyn DaemonLink>, _) = match daemon {
            // A real daemon answers.
            Some(link) => (link, tokio::spawn(async {})),
            None => {
                let (link, daemon) = memory_link(BUILD);
                let link = RecordingLink {
                    inner: link,
                    log: sent.clone(),
                };
                (Box::new(link), Self::answer_nothing(daemon))
            }
        };
        let mut diagnostics = UiDiagnostics::default();
        report_load_problems(&mut diagnostics, &loaded.problems);
        let lua = loaded.host;
        // Copies and URL opens are recorded, not executed.
        let copied: Arc<Mutex<Vec<String>>> = Arc::default();
        let opened: Arc<Mutex<Vec<String>>> = Arc::default();
        {
            let log = copied.clone();
            *lua.registries
                .clipboard
                .lock()
                .unwrap_or_else(|e| e.into_inner()) =
                crate::lua::ClipboardCopy(Arc::new(move |text: &str| {
                    log.lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(text.to_string());
                    true
                }));
            let log = opened.clone();
            *lua.registries
                .url_opener
                .lock()
                .unwrap_or_else(|e| e.into_inner()) =
                crate::lua::UrlOpener(Arc::new(move |url: &str| {
                    log.lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(url.to_string());
                    Ok(())
                }));
        }
        let mut rt = TuiRuntime {
            client: link,
            dictation_rx: tokio::sync::mpsc::unbounded_channel().1,
            dictation_tx: tokio::sync::mpsc::unbounded_channel().0,
            dictation_capture: None,
            dictation_capture_deadline: None,
            dictation_pipeline: None,
            dictation_refine: None,
            dictation_hold_since: None,
            dictation_hold_last_press: None,
            dictation_hold_repeating: false,
            pending_editor: None,
            clipboard_images: Arc::new(NoClipboard),
            leave: Default::default(),
            snapshot: CachedSnapshot::new(TuiSnapshot::from(crate::state::SessionView {
                session_id: Some("s-1".into()),
                working_dir: Some(config_dir.to_string_lossy().into_owned()),
                ..Default::default()
            })),
            surface: SurfaceState {
                parent_draft: None,
                input: InputState::default(),
                history: InputHistory::default(),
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
            config_dir: config_dir.clone(),
            plugin_sources: UiPluginSources { bundle, config_dir },
            ui_plugins: loaded.plugins,
            ui_build: Default::default(),
            plugin_dirs: Vec::new(),
            unlock: false,
            launch_wait: Default::default(),
            render_cache: PanelRenderCache::new(),
            search_cache: Default::default(),
            last_frame_timing: FrameDrawTiming::default(),
            key_buf: KeyBuffer::new(),
            cancel_deadline: None,
            interrupt_transition: None,
            start_instant: Instant::now(),
            arg_fetch_requested: std::collections::HashSet::new(),
            skills_list_requested: false,
            mode_list_requested: None,
            next_mode_picker_id: 0,
            status: status::StatusState::new(BUILD.to_string()),
            lua_ui: lua_ui::LuaUi::isolated(),
            mention: mention_complete::MentionCompleter::new(),
        };
        rt.snapshot.connection = rt.connected_view();
        if let Ok(mut dictation) = rt.lua.registries.dictation.lock() {
            dictation.set_isolated(true);
        }
        let terminal = Terminal::new(TestBackend::new(size.0, size.1))?;
        let mut ui = Self {
            rt,
            terminal,
            size,
            instance_id: NEXT_INSTANCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            frame_id: 0,
            action_id: 0,
            observation: Default::default(),
            sent,
            copied,
            opened,
            responder,
        };
        ui.draw()?;
        Ok(ui)
    }

    /// The daemon's end of a memory link: it answers each request with no
    /// events.
    fn answer_nothing(mut daemon: rb_client::link::MemoryDaemon) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            while let Some((id, request)) = daemon.next_request().await {
                // A resume is the one request the client waits on: the
                // session opens, empty, so a spec sees the switch finish.
                let events = match request {
                    ClientRequest::OpenSession {
                        resume: Some(session_id),
                        ..
                    } => vec![ServerEvent::SessionOpened {
                        earlier: 0,
                        session_id,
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
                    }],
                    _ => Vec::new(),
                };
                daemon.reply(id, events);
            }
        })
    }

    pub(crate) async fn start(&mut self) -> Result<()> {
        self.rt.begin_lua_ui();
        self.finish_effects().await
    }

    pub(crate) async fn finish_effects(&mut self) -> Result<()> {
        self.settle().await?;
        self.draw()
    }

    /// What the loop does between a call into Lua and the next frame: take up
    /// what Lua asked for (a modal, a toast, text for the input box) and send
    /// the requests it queued for the daemon.
    async fn settle(&mut self) -> Result<()> {
        // A picker's pause after a typed letter is over by the next frame.
        self.rt.expire_picker_pauses();
        // Each pass of the live loop compares the state it can only learn by
        // looking at itself (the mode, the turn) and tells the handlers. The
        // same happens between a key and the frame here, so a plugin that
        // hears `mode.changed` behaves the same in a spec.
        //
        // What one pass changes the next one tells: a mode change an action
        // made during the pump reaches the handlers on the loop's next pass,
        // before the next key. A press here is one pass, so keep pairing
        // observe and pump until a pump changes nothing — the handlers then
        // saw every state the frame is drawn from.
        self.rt.observe_lua_events();
        let mut pumped = self.rt.pump_ui_effects().await?;
        for _ in 0..8 {
            if !pumped.changed {
                break;
            }
            self.rt.observe_lua_events();
            pumped = self.rt.pump_ui_effects().await?;
        }
        self.rt.pump_plugin_requests().await;
        Ok(())
    }

    /// Let `ms` of the UI's clocks pass: a picker's pause after a typed
    /// letter, a box that redraws on a timer, the delay of the key hints.
    pub(crate) async fn advance(&mut self, ms: u64) -> Result<()> {
        self.rt.advance_clocks(ms);
        self.settle().await?;
        self.draw()
    }

    /// Draw one frame, as the loop does after each event: panels leave state
    /// behind that the next key reads.
    fn draw(&mut self) -> Result<()> {
        let mut result = Ok(());
        let (drawn, observation) =
            super::inspection::observe(|| self.terminal.draw(|frame| result = self.rt.draw(frame)));
        drawn?;
        self.observation = observation;
        self.frame_id += 1;
        result
    }

    pub(crate) fn check_frame(&self, instance: u64, frame: u64, action: u64) -> Result<()> {
        anyhow::ensure!(
            instance == self.instance_id && frame == self.frame_id && action == self.action_id,
            "stale UI frame or wrong instance; inspect again before submitting input"
        );
        Ok(())
    }

    pub(crate) fn validate_size(size: (u16, u16)) -> Result<()> {
        anyhow::ensure!(
            size.0 > 0 && size.1 > 0 && size.0 <= 500 && size.1 <= 200,
            "UI size must be within 1..500 columns and 1..200 rows"
        );
        Ok(())
    }

    pub(crate) fn frame(&mut self) -> Result<rb_ipc::ui_inspection::UiFrame> {
        use rb_ipc::ui_inspection::*;
        let cells = self
            .terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| UiCell {
                symbol: cell.symbol().to_string(),
                fg: format!("{:?}", cell.fg),
                bg: format!("{:?}", cell.bg),
                underline_color: format!("{:?}", cell.underline_color),
                modifiers: cell.modifier.bits(),
                skip: cell.skip,
            })
            .collect();
        Ok(UiFrame {
            instance_id: self.instance_id,
            frame_id: self.frame_id,
            action_id: self.action_id,
            width: self.size.0,
            height: self.size.1,
            cells,
            cursor: self.observation.cursor.clone(),
            regions: self.observation.regions.clone(),
            state: UiFrameState {
                mode: self.rt.surface.mode.clone(),
                focus: self.rt.surface.focus.clone(),
                hidden_panels: self.rt.surface.hidden_panels.iter().cloned().collect(),
                modals: self.rt.surface.modal_stack.clone(),
            },
            diagnostics: vec![
                self.rt
                    .diagnostics
                    .serialized()
                    .to_string()
                    .chars()
                    .take(8192)
                    .collect(),
            ],
        })
    }

    pub(crate) fn resize(&mut self, width: u16, height: u16) -> Result<()> {
        Self::validate_size((width, height))?;
        self.action_id += 1;
        self.size = (width, height);
        self.terminal.backend_mut().resize(width, height);
        self.terminal.resize(Rect::new(0, 0, width, height))?;
        self.rt.terminal_resized(width, height);
        self.draw()
    }

    pub(crate) async fn paste(&mut self, text: &str) -> Result<()> {
        anyhow::ensure!(text.len() <= 65536, "tester paste exceeds 64 KiB");
        self.action_id += 1;
        self.rt.handle_paste(text).await?;
        self.settle().await?;
        self.draw()
    }

    /// The key a chord stands for, as the terminal delivers it.
    fn key_event(chord: &KeyChord) -> Result<KeyEvent> {
        let mut modifiers = KeyModifiers::NONE;
        if chord.ctrl {
            modifiers |= KeyModifiers::CONTROL;
        }
        if chord.alt {
            modifiers |= KeyModifiers::ALT;
        }
        if chord.shift {
            modifiers |= KeyModifiers::SHIFT;
        }
        let code = match chord.key.as_str() {
            "enter" => KeyCode::Enter,
            "esc" => KeyCode::Esc,
            "space" => KeyCode::Char(' '),
            "tab" => KeyCode::Tab,
            "backtab" => KeyCode::BackTab,
            "backspace" => KeyCode::Backspace,
            "delete" => KeyCode::Delete,
            "up" => KeyCode::Up,
            "down" => KeyCode::Down,
            "left" => KeyCode::Left,
            "right" => KeyCode::Right,
            "pageup" => KeyCode::PageUp,
            "pagedown" => KeyCode::PageDown,
            "home" => KeyCode::Home,
            "end" => KeyCode::End,
            "insert" => KeyCode::Insert,
            other => {
                if let Some(n) = other.strip_prefix('f').and_then(|n| n.parse::<u8>().ok()) {
                    KeyCode::F(n)
                } else {
                    let c = single_char(other.chars())
                        .ok_or_else(|| anyhow!("no key is called {other:?}"))?;
                    // A capital arrives as its character with shift held.
                    let typed = if chord.shift && !chord.ctrl && !chord.alt {
                        shifted_char(c)
                    } else {
                        c
                    };
                    KeyCode::Char(typed)
                }
            }
        };
        Ok(KeyEvent::new(code, modifiers))
    }

    /// Press one chord. `true` when the key asked the UI to quit.
    pub(crate) async fn press(&mut self, chord: &KeyChord) -> Result<bool> {
        let event = Self::key_event(chord)?;
        self.press_event(event).await
    }

    /// Press a key as the terminal reported it. `true` when it asked the UI
    /// to quit.
    pub(crate) async fn press_event(&mut self, event: KeyEvent) -> Result<bool> {
        self.action_id += 1;
        // A spec presses keys with no user typing into the input, so a card
        // does not hold them back. The runtime tests cover the quiet window.
        self.rt.surface.approval_quiet = Default::default();
        self.rt.surface.question.quiet_now();
        let control = self.rt.handle_key(event).await?;
        self.settle().await?;
        self.draw()?;
        Ok(control == LoopControl::Exit)
    }

    /// Type `line` into the input box and press Enter, as a user runs a
    /// command.
    pub(crate) async fn command(&mut self, line: &str) -> Result<()> {
        self.rt.surface.input.text = line.to_string();
        self.rt.surface.input.cursor = line.len();
        let enter = KeyChord {
            key: "enter".to_string(),
            ctrl: false,
            alt: false,
            shift: false,
        };
        self.press(&enter).await.map(|_| ())
    }

    /// Deliver an event the daemon sent.
    pub(crate) async fn receive(&mut self, event: ServerEvent) -> Result<()> {
        self.action_id += 1;
        self.rt.handle_server_event(event).await?;
        self.settle().await?;
        self.draw()
    }

    /// The terminal window gained or lost focus.
    pub(crate) async fn focus(&mut self, focused: bool) -> Result<()> {
        self.action_id += 1;
        self.rt.terminal_focus(focused).await;
        self.settle().await?;
        self.draw()
    }

    /// Deliver a payload the plugin's daemon half sent for this session.
    pub(crate) async fn plugin_event(
        &mut self,
        plugin: String,
        name: String,
        payload: serde_json::Value,
    ) -> Result<()> {
        let session_id = self.rt.snapshot.session_id.clone();
        self.receive(ServerEvent::Plugin {
            session_id,
            plugin,
            name,
            payload,
        })
        .await
    }

    /// Answer a `rb.ui.request` the UI sent: `request` is its place in
    /// [`Self::sent`], counted from 1. With `error` the daemon's handler
    /// failed.
    pub(crate) async fn reply(
        &mut self,
        request: usize,
        reply: serde_json::Value,
        error: Option<String>,
    ) -> Result<()> {
        let sent = self.sent();
        let entry = request
            .checked_sub(1)
            .and_then(|index| sent.get(index))
            .ok_or_else(|| anyhow!("the UI sent {} requests, not {request}", sent.len()))?;
        let Ok(ClientRequest::PluginRequest {
            id, plugin, method, ..
        }) = serde_json::from_value(entry.clone())
        else {
            return Err(anyhow!("request {request} is not a plugin request"));
        };
        self.receive(ServerEvent::PluginReply {
            id,
            plugin,
            method,
            result: reply,
            error,
        })
        .await
    }

    /// The area `panel` has in the active layout, or the whole screen.
    fn rect_of(&self, panel: &str) -> Rect {
        // Reuse the measured frame. A static solve reserves the maximum
        // height of every fitted panel, even an empty one, clipping the
        // transcript in tests. A panel outside the frame still needs a
        // nominal area so a spec can render it against a synthetic state.
        if let Some(rect) = self.rt.render_cache.areas.get(panel)
            && !rect.is_empty()
        {
            return *rect;
        }
        let area = Rect::new(0, 0, self.size.0, self.size.1);
        let layouts = self.rt.lua.registries.layouts.lock().unwrap();
        let active = layouts.active().to_string();
        layouts
            .solve_with_hidden(&active, area, &self.rt.surface.hidden_panels)
            .and_then(|rects| rects.get(panel).copied())
            .unwrap_or(area)
    }

    /// Render `panel` once, against the runtime's snapshot with `state`
    /// merged over it, and return the tree after validation.
    pub(crate) fn render_panel(
        &mut self,
        panel: &str,
        state: Option<serde_json::Value>,
    ) -> Result<RenderNode> {
        let renderer_id = self
            .rt
            .lua
            .registries
            .panels
            .lock()
            .unwrap()
            .get(panel)
            .and_then(|p| p.renderer_id.clone())
            .ok_or_else(|| anyhow!("no panel called {panel:?} has a renderer"))?;
        let rect = self.rect_of(panel);
        let mut json = self.rt.snapshot.serialized().clone();
        if let Some(over) = state {
            merge(&mut json, over);
        }
        let state_lua = self.rt.lua.json_to_value(&json)?;
        let diagnostics_lua = self
            .rt
            .lua
            .json_to_value(self.rt.diagnostics.serialized())?;
        let input = self.rt.lua.input_value(
            &self.rt.surface.input.text,
            self.rt.surface.input.cursor,
            self.rt.surface.input.selection,
        )?;
        let ctx = serde_json::json!({
            "panel_id": panel,
            "area": { "x": rect.x, "y": rect.y, "width": rect.width, "height": rect.height },
            "scroll_offset": self.rt.surface.scroll_offsets.get(panel).copied().unwrap_or(0),
            "mode": self.rt.surface.mode,
            "focus": self.rt.surface.focus,
            "folds": self.rt.surface.folds,
            "thinking_flipped": self.rt.surface.thinking_flipped,
            "transcript_cursor": self.rt.surface.transcript_cursor,
            "transcript_nav": { "active": false, "index": null, "count": 0 },
            "waiting_ms": null,
            "cursor_on": true,
            "search": {
                "mode": false,
                "input": self.rt.surface.search_input,
                "query": self.rt.surface.search_query,
                "matches": self.rt.surface.search_matches,
                "match_count": self.rt.surface.search_matches.len(),
                "current": self.rt.surface.current_match_idx,
                "current_message": null,
            },
        });
        let (node, _) = self.rt.lua.call_panel_render_shared(
            &renderer_id,
            panel,
            ctx,
            &state_lua,
            &diagnostics_lua,
            &input,
            None,
        )?;
        Ok(node)
    }

    /// `panel` as the user sees it: its rows of text.
    pub(crate) fn panel_text(
        &mut self,
        panel: &str,
        state: Option<serde_json::Value>,
    ) -> Result<Vec<String>> {
        let node = self.render_panel(panel, state)?;
        let rect = self.rect_of(panel);
        let mut terminal = Terminal::new(TestBackend::new(rect.width.max(1), rect.height.max(1)))?;
        let themes = self.rt.lua.registries.themes.lock().unwrap();
        terminal.draw(|frame| {
            let area = frame.area();
            render_node_into_styled(node, frame, area, &themes);
        })?;
        Ok(rows(terminal.backend().buffer()))
    }

    /// Run `source` in the UI's VM as the user's own code and return what it
    /// returns. What it asked for is taken up and a frame drawn, as the
    /// loop does after a callback: a window it opened has focus for the
    /// next key.
    pub(crate) async fn eval(&mut self, source: &str) -> Result<serde_json::Value> {
        // The script reads what a callback of the real loop reads.
        self.rt.before_lua();
        let value = self.rt.lua.eval_json(source)?;
        self.settle().await?;
        self.draw()?;
        Ok(value)
    }

    /// The whole screen as an SVG picture, `Reset` in the active theme's
    /// palette colors.
    pub(crate) fn snapshot_svg(&mut self) -> Result<String> {
        self.draw()?;
        let defaults = {
            let themes = self
                .rt
                .lua
                .registries
                .themes
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let fallback = super::snapshot::Defaults::default();
            super::snapshot::Defaults {
                fg: themes.base_color("fg").unwrap_or(fallback.fg),
                bg: themes.base_color("bg").unwrap_or(fallback.bg),
            }
        };
        Ok(super::snapshot::svg(
            self.terminal.backend().buffer(),
            self.observation.cursor.as_ref(),
            defaults,
        ))
    }

    /// The last frame drawn, cell by cell, and where it put the cursor: what
    /// a real terminal shows of this UI. Every action draws one.
    pub(crate) fn last_frame(&self) -> (&Buffer, Option<rb_ipc::ui_inspection::UiCursor>) {
        (
            self.terminal.backend().buffer(),
            self.observation.cursor.clone(),
        )
    }

    /// The whole screen as text.
    pub(crate) fn screen(&mut self) -> Result<Vec<String>> {
        self.draw()?;
        Ok(rows(self.terminal.backend().buffer()))
    }

    /// The notices the UI wrote to the transcript for the user.
    pub(crate) fn notices(&self) -> Vec<String> {
        self.rt
            .snapshot
            .transcript
            .messages
            .iter()
            .filter(|message| message.role == rb_schema::transcript::Role::System)
            .flat_map(|message| message.content.iter())
            .filter_map(|block| match block {
                rb_schema::transcript::ContentBlock::Text { text } => Some(text.clone()),
                // A command's answer reads as its title, lines and table.
                rb_schema::transcript::ContentBlock::CommandNotice {
                    title,
                    lines,
                    table,
                    ..
                } => Some(
                    title
                        .iter()
                        .cloned()
                        .chain(lines.iter().cloned())
                        .chain(table.iter().map(|r| format!("{} {}", r.key, r.desc)))
                        .collect::<Vec<_>>()
                        .join("\n"),
                ),
                _ => None,
            })
            .collect()
    }

    /// What the UI reported about itself: plugin load problems, renderer
    /// errors.
    pub(crate) fn diagnostics(&mut self) -> serde_json::Value {
        self.rt.diagnostics.serialized().clone()
    }

    /// The texts copied to the (recorded, never real) clipboard.
    pub(crate) fn copied(&self) -> Vec<String> {
        self.copied
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// The URLs handed to the (recorded, never real) browser opener.
    pub(crate) fn opened(&self) -> Vec<String> {
        self.opened
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// The requests the UI sent the daemon, oldest first.
    pub(crate) fn sent(&self) -> Vec<serde_json::Value> {
        self.sent.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

/// The rows of a buffer, trailing blanks cut.
fn rows(buffer: &Buffer) -> Vec<String> {
    let area = buffer.area;
    (0..area.height)
        .map(|y| {
            let row: String = (0..area.width)
                .map(|x| buffer[(x, y)].symbol().to_string())
                .collect();
            row.trim_end().to_string()
        })
        .collect()
}

/// `over` merged into `base`: objects key by key, anything else replaced.
fn merge(base: &mut serde_json::Value, over: serde_json::Value) {
    match (base, over) {
        (serde_json::Value::Object(base), serde_json::Value::Object(over)) => {
            for (key, value) in over {
                match base.get_mut(&key) {
                    Some(slot) => merge(slot, value),
                    None => {
                        base.insert(key, value);
                    }
                }
            }
        }
        (slot, over) => *slot = over,
    }
}
