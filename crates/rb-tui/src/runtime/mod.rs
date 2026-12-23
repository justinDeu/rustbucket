//! Wave 4 TUI runtime — Lua-driven event loop cutover.
//!
//! `TuiRuntime::start` replaces the hardcoded `run_loop`/`draw` pair in
//! `mod.rs`. The hardcoded path remains for compatibility but is no longer
//! called from `run` or `run_attach`.

use anyhow::{Result, anyhow};
use crossterm::event::{Event, EventStream, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use futures_util::StreamExt;
use ratatui::DefaultTerminal;
use ratatui::layout::Rect;
use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use crate::{
    actions::{InputAction, UiAction},
    clipboard,
    commands::{ArgComplete, CommandError, CommandSpec, DuringTurn, parse_slash},
    diagnostics::{UiDiagnostic, UiDiagnosticKind, UiDiagnosticSeverity, UiDiagnostics},
    events::reduce_server_event,
    input_layout,
    keymap::{KeyChord, KeyResolution, canonical_char_key, shifted_char, single_char},
    lua::{
        AcItemData, AcPopupCall, AcPopupDraw, AcRow, AcRowsCall, CommandResult, UiLuaHost,
        UiPlugin, UiPluginSources,
    },
    mention::{MentionRead, extract_mentions, mention_max_bytes, read_mention},
    recovery::{component_error_node, restore_terminal_safely},
    render_tree::{RenderNode, visual_width},
    state::{CachedSnapshot, InputState, PendingSubmission, SurfaceState, TuiSnapshot},
    terminal,
    theme::ThemeRegistry,
};
use rb_client::link::DaemonLink;
use rb_ipc::{ClientRequest, Delivery, ImageInput, MentionPayload, ServerEvent};

// ---------------------------------------------------------------------------
// Public surface types
// ---------------------------------------------------------------------------

pub struct TuiStartArgs {
    pub resume: Option<String>,
    pub provider: String,
    pub model: String,
    /// The config directory (`RUSTBUCKET_CONFIG_DIR` or the default).
    pub config_dir: std::path::PathBuf,
    /// Directories from `--add-dir`, absolute, added to the session's
    /// workspace when it opens.
    pub add_dirs: Vec<String>,
    /// Directories from `--plugin-dir`, absolute. Every session this client
    /// opens or reopens loads them as session plugins.
    pub plugin_dirs: Vec<String>,
    /// This client's build, compared with the daemon's for the status line.
    pub build_id: String,
    /// The plugins embedded in this binary. The UI loads the `ui/` half of
    /// each bundled plugin the daemon lists from it.
    pub bundle: crate::lua::Bundle,
    /// Give the session self-dev rights (`--self-dev`).
    pub self_dev: bool,
    /// Start the first session in `dangerous` and unlock it
    /// (`--dangerous`). The unlock covers that session, reconnects to it
    /// included: a session opened later from the picker starts as the config
    /// says.
    pub dangerous: bool,
    /// The view a TUI of another build saved before it started this binary
    /// in its place, after a daemon swap: restored once the session opens.
    pub resume_view: Option<resume_view::ResumeView>,
}

/// The `--dangerous` flag of a startup that opened the session picker. It
/// belongs to the session picked from that picker. Dismissing the picker, or
/// any other switch, drops it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum LaunchWait {
    #[default]
    None,
    /// The startup picker is to open, or is open. `None` until an overlay
    /// opens; then its [`lua_ui::PickerState::seq`]. Only that instance can
    /// make a pick for the flag: a picker that opens later, however it got
    /// its id, cannot.
    Picker(Option<u64>),
    /// A pick was made from it; the session opens next.
    Picked,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoopControl {
    Continue,
    Exit,
}

// ---------------------------------------------------------------------------
// Key sequence buffer (lives on the stack, not in SurfaceState, to avoid
// borrow complexity; reset on 1-second inactivity).
// ---------------------------------------------------------------------------

struct KeyBuffer {
    chords: Vec<KeyChord>,
    last_key: Option<Instant>,
}

impl KeyBuffer {
    fn new() -> Self {
        Self {
            chords: Vec::new(),
            last_key: None,
        }
    }

    /// Add a key at `now`. A prefix older than a second is dropped, unless
    /// `keep` says the key hints list it: a reader of the hints must not lose
    /// the chord.
    fn push(&mut self, chord: KeyChord, now: Instant, keep: bool) {
        if !keep
            && let Some(last) = self.last_key
            && now.saturating_duration_since(last) > Duration::from_secs(1)
        {
            self.chords.clear();
        }
        self.chords.push(chord);
        self.last_key = Some(now);
    }

    fn clear(&mut self) {
        self.chords.clear();
        self.last_key = None;
    }

    fn as_slice(&self) -> &[KeyChord] {
        &self.chords
    }
}

// ---------------------------------------------------------------------------
// Per-panel render cache (last good RenderNode)
// ---------------------------------------------------------------------------

struct PanelRenderCache {
    nodes: BTreeMap<String, RenderNode>,
    areas: BTreeMap<String, Rect>,
}

impl PanelRenderCache {
    fn new() -> Self {
        Self {
            nodes: BTreeMap::new(),
            areas: BTreeMap::new(),
        }
    }

    fn store(&mut self, panel_id: &str, node: RenderNode) {
        self.nodes.insert(panel_id.to_string(), node);
    }

    fn get(&self, panel_id: &str) -> Option<&RenderNode> {
        self.nodes.get(panel_id)
    }
}

// ---------------------------------------------------------------------------
// Per-frame draw timing (attribution for the fixed draw-loop overhead)
// ---------------------------------------------------------------------------

/// Microsecond splits for the last completed draw, summed across panels.
///
/// Search, layout predicates, `state_build_us` and `panels_render_us` are
/// frame-level; the remaining fields accumulate the per-panel splits emitted by
/// `draw_panel`. Kept as plain counters so recording them costs a few `u64`
/// adds per frame; read back by the draw-overhead attribution test.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct FrameDrawTiming {
    /// Committed-search refresh, once per frame.
    pub search_us: u64,
    /// Layout visibility callbacks, including their snapshot conversion.
    pub layout_predicates_us: u64,
    /// Snapshot + diagnostics serialization and Lua conversion, once per frame.
    pub state_build_us: u64,
    /// Per-panel ctx assembly + Lua-value conversion.
    pub ctx_us: u64,
    /// Per-panel Lua render call.
    pub lua_us: u64,
    /// Per-panel Lua-value → RenderNode conversion + validation.
    pub node_us: u64,
    /// Per-panel widget painting (render_node_into_styled).
    pub widget_us: u64,
    /// Per-panel panel_state read-back.
    pub state_us: u64,
    /// Per-panel renderer-id + disabled bookkeeping (registry locks) before the
    /// render call.
    pub lookup_us: u64,
    /// Per-panel clone of the render tree into the fallback cache.
    pub store_us: u64,
    /// Whole panel loop, as reported in the frame trace.
    pub panels_render_us: u64,
}

// ---------------------------------------------------------------------------
// TuiRuntime
// ---------------------------------------------------------------------------

pub struct TuiRuntime {
    diagrams: diagrams::Surface,
    client: Box<dyn DaemonLink>,
    snapshot: CachedSnapshot,
    surface: SurfaceState,
    diagnostics: UiDiagnostics,
    lua: UiLuaHost,
    config_dir: std::path::PathBuf,
    /// Where this client reads the plugin files the daemon lists.
    plugin_sources: UiPluginSources,
    /// The plugins `lua` was built from: the set a session's plugins are
    /// compared with (architecture 7.2).
    ui_plugins: Vec<UiPlugin>,
    /// What else the VM was built from: the set's keys, the project's files
    /// and whose word the set is. A session of another project, or one whose
    /// plugins bind other keys, builds the VM again.
    ui_build: crate::lua::UiBuild,
    /// `--plugin-dir` of this client, sent with every `OpenSession`.
    plugin_dirs: Vec<String>,
    /// The launch (`--dangerous`) unlocked the session on screen: a reopen
    /// after a daemon restart unlocks it again, without forcing its mode.
    /// Cleared by [`TuiRuntime::complete_switch`] when the client moves to
    /// another session.
    unlock: bool,
    /// Where `--dangerous` waits when `--resume` opened the picker: for the
    /// session picked from that picker, and nowhere else.
    launch_wait: LaunchWait,
    render_cache: PanelRenderCache,
    /// The matches of the active search query, and the snapshot they were
    /// computed from, so a frame extends them instead of re-walking history.
    search_cache: transcript_ops::SearchCache,
    /// Timing splits for the most recent frame. Overwritten every `draw`; read
    /// by the draw-overhead attribution test.
    last_frame_timing: FrameDrawTiming,
    playback: Option<playback::Playback>,
    key_buf: KeyBuffer,
    cancel_deadline: Option<Instant>,
    /// Repeated Escapes before the selected next turn is observed share an id.
    interrupt_transition: Option<(String, bool)>,
    /// Anchor for the streaming-cursor blink phase. The phase is
    /// `(elapsed_ms / period) % 2`, so the cursor toggles every period (500ms
    /// by default) in lockstep with the wall clock the loop wakes against.
    start_instant: Instant,
    /// Dynamic argument-completion sources ("modes", "providers", ...) for
    /// which a list request has already been sent this session. Guards the lazy
    /// fetch-on-first-use so we ask the daemon at most once per source.
    arg_fetch_requested: std::collections::HashSet<String>,
    /// True when the user explicitly ran `/skills`, so the next `CommandList`
    /// event should print the skills to the transcript. The daemon also
    /// pushes `CommandList` at session open (to register the commands);
    /// that push must NOT print, or every startup dumps "skills: none".
    skills_list_requested: bool,
    /// The session and request token of the explicit `/mode` waiting for a list.
    mode_list_requested: Option<(String, u64)>,
    next_mode_picker_id: u64,
    // --- native dictation (speech-to-text) ---
    /// Receiver for pipeline events (phase changes, ready text, errors). Polled
    /// in `run_loop`'s `select!` so the indicator updates as the background task
    /// progresses without ever blocking the UI.
    dictation_rx: tokio::sync::mpsc::UnboundedReceiver<crate::dictation::DictationEvent>,
    /// Sender cloned into each spawned pipeline. The runtime keeps the original
    /// so the channel it polls never closes while the runtime lives.
    dictation_tx: tokio::sync::mpsc::UnboundedSender<crate::dictation::DictationEvent>,
    /// The live ffmpeg recording, present only while in the Recording phase.
    dictation_capture: Option<crate::dictation::capture::CaptureHandle>,
    /// Deadline for the recording-length cap. ffmpeg stops itself at
    /// `-t max_seconds`; this fires shortly after (cap + grace) so the loop
    /// finalizes the WAV and hands it to STT instead of leaving the phase
    /// wedged in Recording. `None` when not recording or when the cap is 0.
    dictation_capture_deadline: Option<std::time::Instant>,
    /// Handle to the running transcription task, so it can be aborted on
    /// quit. `None` when idle or recording. (Refine runs in the daemon, not
    /// this task.)
    dictation_pipeline: Option<tokio::task::JoinHandle<()>>,
    /// Resolved refine parameters for the in-flight dictation. Set when STT is
    /// spawned (if refine is configured); consumed when the transcript arrives
    /// to fire the daemon `RefineDictation` request. `None` => insert raw.
    dictation_refine: Option<crate::dictation::DictationRefineParams>,
    /// Hold-to-talk: instant of the FIRST hold-key Press in the current
    /// gesture (the key-repeat stream is collapsed into one hold). `None` when
    /// no hold gesture is in progress.
    dictation_hold_since: Option<std::time::Instant>,
    /// Hold-to-talk: instant of the most recent hold-key Press. The silence-gap
    /// deadline is `last_press + gap`; when it elapses with no new press the key
    /// was released. `None` when not holding.
    dictation_hold_last_press: Option<std::time::Instant>,
    /// Hold-to-talk: set once a second press (the first auto-repeat) confirms
    /// the key is held rather than tapped. Drives the tap-vs-hold decision on
    /// release and switches the silence gap from the long initial window to the
    /// short repeat window.
    dictation_hold_repeating: bool,
    /// Daemon link and reconnect run, which the status line reports.
    status: status::StatusState,
    /// What the UI Lua API put on screen and the events it listens for.
    lua_ui: lua_ui::LuaUi,
    /// The files and paths an `@` mention completes.
    mention: mention_complete::MentionCompleter,
    /// An editor run a key asked for. The loop runs it at its top, where it
    /// can hand over the terminal and stop reading input events.
    pending_editor: Option<editor::EditorJob>,
    /// Where the UI copies and pastes images. The system clipboard, or a
    /// fake in a test.
    clipboard_images: std::sync::Arc<dyn clipboard::ClipboardImages>,
    /// A switch away from the session on show that waits for the user's yes.
    leave: pickers::LeaveState,
}

mod helpers;
pub(crate) use helpers::*;
pub(crate) use images::Attachment;
// ---------------------------------------------------------------------------
mod autocomplete;
pub(crate) use autocomplete::{AcContext, AcItem};
mod actions;
pub(crate) use actions::{is_owner_command, owner_only, saves_settings};
pub(crate) mod approval_card;
mod convert;
pub(crate) mod diagrams;
mod dictation;
mod draw;
mod earlier;
mod editor;
mod events;
pub mod fixture;
mod focus_stack;
mod ground;
pub mod harness;
mod headless;
mod images;
mod input;
pub mod inspect;
mod inspection;
mod lifecycle;
pub(crate) mod login_url;
mod lua_ui;
mod mention_complete;
mod mouse;
mod overlay;
pub(crate) mod paste;
mod picker_nodes;
mod pickers;
mod playback;
mod plugin_channel;
pub(crate) mod preview;
mod questions;
pub mod resume_view;
pub use inspect::Inspection;
pub use questions::{QuestionCard, QuestionEntry, QuestionTable, QuestionVm};
mod history;
pub(crate) mod render;
pub(crate) mod scroll;
pub(crate) mod snapshot;
mod status;
mod transcript_ops;
pub(crate) mod win_input;
pub(crate) mod windows;
pub(crate) use headless::HeadlessUi;
pub use render::{
    DeferredFloat, draw_floats, render_node_collecting, render_node_into, render_node_into_styled,
    resolve_float_rect,
};

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod approval_card_tests;
#[cfg(test)]
mod chrome_tests;
#[cfg(test)]
mod dictation_command_tests;
#[cfg(test)]
mod file_card_tests;
#[cfg(test)]
mod frame_cost_tests;
#[cfg(test)]
mod ground_tests;
#[cfg(test)]
mod history_cost_tests;
#[cfg(test)]
mod history_tests;
#[cfg(test)]
mod image_tests;
#[cfg(test)]
mod inspect_tests;
#[cfg(test)]
mod jump_bottom_tests;
#[cfg(test)]
mod keymap_action_tests;
#[cfg(test)]
mod live_tests;
#[cfg(test)]
mod lua_ui_tests;
#[cfg(test)]
mod mention_tests;
#[cfg(test)]
mod node_tests;
#[cfg(test)]
mod paging_tests;
#[cfg(test)]
mod picker_nodes_tests;
#[cfg(test)]
mod resume_tests;
#[cfg(test)]
mod retry_block_tests;
#[cfg(test)]
mod slash_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod windows_tests;
