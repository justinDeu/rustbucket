//! What the UI Lua API puts on the runtime: pickers, toasts, the input box,
//! and the events handlers hear.
//!
//! Lua calls queue effects (`lua::UiEffect`). The runtime takes them up
//! before its next Lua call and before each frame, so a call never changes
//! the runtime in the middle of Lua. What is on screen is the runtime's: the
//! overlay stack, a picker's query and selection, the toasts. Lua supplies
//! the content and reacts.

use super::overlay::{OverlayStyles, centered, hints, pad_to};
use super::*;
use crate::lua::{
    DEFAULT_TOAST_MS, HandlerError, MAX_OVERLAYS, PickerItem, PickerItems, PickerRender,
    PickerSpec, Toast, ToastLevel, UiEffect,
};
use crate::mention::fuzzy_match_indices;
use crate::win_geometry::WinId;
use serde_json::{Value as Json, json};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// How long after the last keystroke a picker's `items` function runs.
const PICKER_DEBOUNCE: Duration = Duration::from_millis(50);
/// Rows of a picker that sits at an edge and sets no `max_height`, and of
/// an unconstrained `picker_list` node.
pub(super) const COMPACT_PICKER_ROWS: u16 = 12;
/// How long the highlight rests on an entry before `on_highlight` hears of it.
const PICKER_HIGHLIGHT_PAUSE: Duration = Duration::from_millis(60);
/// The toasts on screen. The oldest leaves when another comes.
const MAX_TOASTS: usize = 5;

/// What a picker shows for one entry of its list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Shown {
    /// Where the entry is in the list.
    pub index: usize,
    /// The characters of the label the query matched.
    pub positions: Vec<usize>,
}

/// The entries of `items` that `query` keeps, best match first. An empty query
/// keeps all of them in order. A fuzzy query matches its letters in order,
/// and any other matches a stretch of the text, with case ignored. The label
/// and the detail are both searched, and only the label shows what matched.
pub(super) fn filter_items(items: &[PickerItem], query: &str, fuzzy: bool) -> Vec<Shown> {
    if query.is_empty() {
        return (0..items.len())
            .map(|index| Shown {
                index,
                positions: Vec::new(),
            })
            .collect();
    }
    let needle = query.to_lowercase();
    let mut kept: Vec<(i64, Shown)> = Vec::new();
    for (index, item) in items.iter().enumerate() {
        let found = if fuzzy {
            fuzzy_match_indices(query, &item.label)
                .map(|(score, positions)| (score + 1000, positions))
                .or_else(|| {
                    let detail = item.detail.as_deref()?;
                    fuzzy_match_indices(query, detail).map(|(score, _)| (score, Vec::new()))
                })
        } else {
            let label = item.label.to_lowercase();
            match label.find(&needle) {
                Some(at) => {
                    let start = label[..at].chars().count();
                    let len = needle.chars().count();
                    Some((1000, (start..start + len).collect()))
                }
                None => item
                    .detail
                    .as_deref()
                    .filter(|d| d.to_lowercase().contains(&needle))
                    .map(|_| (0, Vec::new())),
            }
        };
        if let Some((score, positions)) = found {
            kept.push((score, Shown { index, positions }));
        }
    }
    if fuzzy {
        // `sort_by` is stable: entries of one score stay in list order.
        kept.sort_by(|a, b| b.0.cmp(&a.0));
    }
    kept.into_iter().map(|(_, shown)| shown).collect()
}

/// The entries `query` keeps by words: it is split on whitespace and every
/// word must be a case-insensitive substring of the label and the detail
/// together, in any order. List order is kept. The label shows what matched.
pub(super) fn filter_words(items: &[PickerItem], query: &str) -> Vec<Shown> {
    let words: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
    let mut kept = Vec::new();
    for (index, item) in items.iter().enumerate() {
        let label = item.label.to_lowercase();
        let hay = match item.detail.as_deref() {
            Some(detail) => format!("{label} {}", detail.to_lowercase()),
            None => label.clone(),
        };
        if !words.iter().all(|w| hay.contains(w.as_str())) {
            continue;
        }
        let mut positions = std::collections::BTreeSet::new();
        for word in &words {
            let mut from = 0;
            while let Some(at) = label[from..].find(word.as_str()) {
                let start = label[..from + at].chars().count();
                positions.extend(start..start + word.chars().count());
                from += at + word.len().max(1);
                if from >= label.len() {
                    break;
                }
            }
        }
        kept.push(Shown {
            index,
            positions: positions.into_iter().collect(),
        });
    }
    kept
}

/// A row of a picker with headings: a heading, or an entry by its place in
/// `shown`. Lives with the shared list painting in `picker_nodes`.
pub(super) struct PickerState {
    pub spec: PickerSpec,
    pub query: String,
    /// The list as the source gave it: the fixed one, or what `items` last
    /// returned. Behind an `Arc` so a frame's `PickerView` copies it for
    /// free.
    pub items: Arc<Vec<PickerItem>>,
    /// The fixed list in named groups, once a refresh named one
    /// (`rb.ui.picker.refresh` with `opts.group`): the list the picker
    /// opened with first, then each named group as it was first set, and
    /// `items` is their join. `None` until a caller names a group, and
    /// `None` again after a whole-list refresh.
    groups: Option<Vec<(String, Vec<PickerItem>)>>,
    pub shown: Arc<Vec<Shown>>,
    /// A position in `shown`.
    pub selected: usize,
    /// Entries marked in a multi picker, as places in `items`.
    pub marked: std::collections::BTreeSet<usize>,
    /// When `items` runs next for a query that changed.
    pub refresh_at: Option<Instant>,
    /// When `on_highlight` hears of the entry the highlight rests on.
    pub highlight_due: Option<Instant>,
    /// The entry `on_highlight` heard of last, with the list it was in.
    pub highlight_sent: Option<(u64, usize)>,
    /// Bumped when `items` is replaced, so a preview knows its entry moved.
    pub generation: u64,
    pub preview: Option<PreviewCache>,
    pub error: Option<String>,
    /// What the `picker.row` hook answered, by item.
    pub row_cache: crate::lua::RowCache,
    /// Which overlay this is, among all the ones opened. Set when it opens.
    pub seq: u64,
}

pub(super) struct PreviewCache {
    index: usize,
    generation: u64,
    pub(super) node: std::result::Result<Arc<RenderNode>, String>,
}

impl PickerState {
    fn new(spec: PickerSpec) -> Self {
        let query = spec.initial_query.clone();
        let items = match &spec.items {
            PickerItems::Fixed(items) => Arc::new(items.clone()),
            PickerItems::Query(_) => Arc::new(Vec::new()),
        };
        let mut state = Self {
            spec,
            query,
            items,
            groups: None,
            shown: Arc::new(Vec::new()),
            selected: 0,
            marked: Default::default(),
            refresh_at: None,
            row_cache: Default::default(),
            highlight_due: None,
            highlight_sent: None,
            generation: 0,
            preview: None,
            error: None,
            seq: 0,
        };
        state.refilter();
        if let Some(start) = state.spec.selected
            && let Some(at) = state.shown.iter().position(|s| s.index == start)
        {
            state.selected = at;
            state.schedule_highlight();
        }
        state
    }

    /// Show what the query keeps of a fixed list, or all of what `items`
    /// gave.
    fn refilter(&mut self) {
        self.shown = Arc::new(match &self.spec.items {
            PickerItems::Fixed(_) if self.spec.words => filter_words(&self.items, &self.query),
            PickerItems::Fixed(_) => filter_items(&self.items, &self.query, self.spec.fuzzy),
            PickerItems::Query(_) => filter_items(&self.items, "", true),
        });
        self.selected = 0;
        self.schedule_highlight();
    }

    /// The entry the highlight rests on, with the list it is in.
    fn highlighted(&self) -> Option<(u64, usize)> {
        self.selected_index().map(|i| (self.generation, i))
    }

    /// Start the pause after which `on_highlight` hears of the entry under
    /// the highlight, unless it heard of that one already. Every move starts
    /// the pause again, so holding an arrow key calls it once at the end.
    fn schedule_highlight(&mut self) {
        if self.spec.on_highlight.is_none() {
            return;
        }
        self.highlight_due = match self.highlighted() {
            Some(now) if self.highlight_sent != Some(now) => {
                Some(Instant::now() + PICKER_HIGHLIGHT_PAUSE)
            }
            _ => None,
        };
    }

    fn replace_items(&mut self, items: Vec<PickerItem>) {
        self.items = Arc::new(items);
        self.marked.clear();
        self.generation += 1;
        self.refilter();
    }

    /// Replace one named group of the fixed list
    /// (`rb.ui.picker.refresh` with `opts.group`): the whole list becomes
    /// the groups joined in order, so a caller that owns only the group
    /// leaves the rest of the list — and the work of building it — alone.
    /// The first group refresh puts the list the picker opened with in
    /// front as the unnamed group.
    fn replace_group(&mut self, name: &str, items: Vec<PickerItem>) {
        let groups = self
            .groups
            .get_or_insert_with(|| vec![(String::new(), (*self.items).clone())]);
        match groups.iter_mut().find(|(held, _)| held == name) {
            Some((_, slot)) => *slot = items,
            None => groups.push((name.to_string(), items)),
        }
        let joined = groups
            .iter()
            .flat_map(|(_, items)| items.iter().cloned())
            .collect();
        self.replace_items(joined);
    }

    pub(super) fn selected_index(&self) -> Option<usize> {
        self.shown.get(self.selected).map(|s| s.index)
    }

    /// Arrow keys cycle through the filtered list. Paging and marking an
    /// entry with Tab still stop at the ends.
    fn cycle(&mut self, delta: isize) {
        if !self.shown.is_empty() {
            self.selected =
                (self.selected as isize + delta).rem_euclid(self.shown.len() as isize) as usize;
        }
    }

    fn move_by(&mut self, delta: isize) {
        if self.shown.is_empty() {
            return;
        }
        let last = self.shown.len() - 1;
        self.selected = if delta < 0 {
            self.selected.saturating_sub(delta.unsigned_abs())
        } else {
            (self.selected + delta as usize).min(last)
        };
    }

    /// The entries `Enter` chooses: the marked ones of a multi picker, or the
    /// highlighted one.
    fn chosen(&self) -> Vec<PickerItem> {
        if self.spec.multi && !self.marked.is_empty() {
            return self
                .marked
                .iter()
                .filter_map(|i| self.items.get(*i).cloned())
                .collect();
        }
        self.selected_index()
            .and_then(|i| self.items.get(i).cloned())
            .into_iter()
            .collect()
    }

    /// The query changed: a fixed list is filtered at once and a function is
    /// asked after a pause.
    fn query_changed(&mut self) {
        match self.spec.items {
            PickerItems::Fixed(_) => self.refilter(),
            PickerItems::Query(_) => self.refresh_at = Some(Instant::now() + PICKER_DEBOUNCE),
        }
    }
}

struct ToastState {
    toast: Toast,
    expires: Instant,
}

/// What the runtime last saw, to tell when something changed.
#[derive(Default)]
struct Seen {
    mode: String,
    /// The active theme id; empty until the first look.
    theme: String,
    turn_running: bool,
    turn_started: Option<Instant>,
    /// How the turn that runs ends, as `turn.finished` reports it.
    stop_reason: Option<&'static str>,
}

/// Where a desktop notification goes. The terminal, unless a test listens.
type DesktopSink = Box<dyn FnMut(&[u8]) + Send>;

/// What kind of thing a host notice tells of. The msg layer hears it as the
/// `kind` field.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum NoticeKind {
    /// A notice the daemon sent (`ServerEvent::Info` / `Error`).
    Daemon,
    /// A function the UI called failed: shown in `/health`'s UI tab too.
    Error,
    /// `rb.ui.notify`, or a notice the host made itself.
    Notify,
    /// A command's structured answer, which the transcript shows when no
    /// msg layer takes it.
    Command,
    /// Words the transcript or connection indicator already covers. A
    /// msg layer keeps them in the history and shows them nowhere.
    Echo,
}

impl NoticeKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Daemon => "daemon",
            Self::Error => "error",
            Self::Notify => "notify",
            Self::Command => "command",
            Self::Echo => "echo",
        }
    }
}

/// A notice the host shows: what a msg layer claims (`rb.ui.msg_claim`) and,
/// failing that, what the native toast is for. What else the notice does on
/// screen (a transcript line, the status line, a diagnostic) happens whether
/// or not a claim stands.
pub(super) struct HostNotice {
    text: String,
    title: Option<String>,
    level: ToastLevel,
    kind: NoticeKind,
    source: String,
    /// `rb.ui.notify`'s `desktop`: for the msg layer, which sends the
    /// terminal notification itself for a claimed notice.
    desktop: bool,
    /// How long the notice stays, when it names a time. The msg layer picks
    /// one for a notice that names none; the native toast uses
    /// `DEFAULT_TOAST_MS`.
    timeout_ms: Option<u64>,
    /// Whether the native toast shows this notice when no claim took it.
    /// Notices with a home on screen already (`self.notice`'s transcript
    /// line) stay there instead.
    toast_fallback: bool,
    /// A command's structured answer, for a msg layer that shows it in the
    /// transcript itself (`node` in the claim's message).
    block: Option<rb_schema::transcript::ContentBlock>,
}

impl HostNotice {
    /// A notice the daemon sent.
    pub(super) fn daemon(text: String, level: ToastLevel) -> Self {
        Self {
            text,
            title: None,
            level,
            kind: NoticeKind::Daemon,
            source: "daemon".into(),
            desktop: false,
            timeout_ms: None,
            toast_fallback: true,
            block: None,
        }
    }

    /// A function a plugin or the user handed over failed.
    pub(super) fn callback_error(text: String, source: String) -> Self {
        Self {
            text,
            title: None,
            level: ToastLevel::Error,
            kind: NoticeKind::Error,
            source,
            desktop: false,
            timeout_ms: None,
            toast_fallback: true,
            block: None,
        }
    }

    /// A notice the host made itself, already covered on screen: an
    /// `echo` for the msg layer, which routes the kind nowhere.
    pub(super) fn ui(text: String, level: ToastLevel) -> Self {
        Self {
            text,
            title: None,
            level,
            kind: NoticeKind::Echo,
            source: "ui".into(),
            desktop: false,
            timeout_ms: None,
            toast_fallback: false,
            block: None,
        }
    }

    /// A command's structured answer: the transcript shows the block when no
    /// msg layer takes the notice, so a UI without one still answers there.
    pub(super) fn command(text: String, block: rb_schema::transcript::ContentBlock) -> Self {
        Self {
            text,
            title: None,
            level: ToastLevel::Info,
            kind: NoticeKind::Command,
            source: "ui".into(),
            desktop: false,
            timeout_ms: None,
            toast_fallback: false,
            block: Some(block),
        }
    }

    /// A `rb.ui.notify` call.
    pub(super) fn notify(toast: Toast) -> Self {
        Self {
            text: toast.text,
            title: None,
            level: toast.level,
            kind: NoticeKind::Notify,
            source: toast.source,
            desktop: toast.desktop,
            timeout_ms: toast.timeout_ms,
            toast_fallback: true,
            block: None,
        }
    }

    /// A problem found while loading the files the UI was built from: the
    /// broken `init.lua`, most often. Without a claim the native toast says
    /// it, so a UI that cannot build its msg layer still shows its error.
    pub(super) fn load_problem(problem: &crate::lua::UiLoadProblem) -> Self {
        Self {
            text: match &problem.plugin {
                Some(plugin) => format!("plugin {plugin}: {}", problem.message),
                None => problem.message.clone(),
            },
            title: None,
            level: if problem.error {
                ToastLevel::Error
            } else {
                ToastLevel::Warn
            },
            kind: NoticeKind::Error,
            source: problem.file.clone().unwrap_or_else(|| "ui config".into()),
            desktop: false,
            timeout_ms: None,
            toast_fallback: true,
            block: None,
        }
    }

    /// The table the msg layer's claim handler hears.
    fn to_json(&self) -> Json {
        let mut msg = json!({
            "text": self.text,
            "level": self.level.as_str(),
            "kind": self.kind.as_str(),
            "source": self.source,
        });
        if let Some(title) = &self.title {
            msg["title"] = json!(title);
        }
        if self.desktop {
            msg["desktop"] = json!(true);
        }
        // Absent when the notice names no time: the msg layer then picks one
        // from the level and the length of the text.
        if let Some(timeout_ms) = self.timeout_ms {
            msg["timeout_ms"] = json!(timeout_ms);
        }
        if let Some(block) = &self.block
            && let Ok(node) = serde_json::to_value(block)
        {
            msg["node"] = node;
        }
        msg
    }
}

/// A `rb.ui.question.answer` or `decline` call waiting for the loop.
pub(super) struct QueuedAnswer {
    id: String,
    choice: String,
    values: Option<serde_json::Map<String, serde_json::Value>>,
}

/// One answer taken off the queue, in the wire's shape: the question's id,
/// its choice and the form's values.
pub(super) type TakenAnswer = (
    String,
    String,
    Option<serde_json::Map<String, serde_json::Value>>,
);

/// What one long part of the picker context was last built from, so
/// [`TuiRuntime::publish_input`] rebuilds it only when its source moved.
/// Each entry is the list the part published with the scalars beside it.
pub(super) struct ModelPart {
    models: Vec<String>,
    details: std::collections::BTreeMap<String, rb_ipc::ModelDetail>,
    current: Option<String>,
    provider: Option<String>,
    window: Option<u32>,
}

#[derive(Default)]
pub(super) struct PickerParts {
    model: Option<ModelPart>,
    provider: Option<(Vec<rb_ipc::ProviderInfo>, Option<String>)>,
}

pub(super) struct LuaUi {
    pub overlays: Vec<PickerState>,
    /// Counts the overlays opened, so each has an identity of its own.
    pub overlay_seq: u64,
    /// Which window last painted each `render = "nodes"` picker's nodes:
    /// where that picker's keys go while the window has focus. Rebuilt
    /// every frame by `picker_nodes::scope`.
    pub picker_hosts: HashMap<String, WinId>,
    /// The nodes pickers whose preview node the last frame painted: the
    /// ones whose preview cache stays fresh.
    pub picker_previews: HashSet<String>,
    toasts: Vec<ToastState>,
    /// `rb.ui.input.submit` calls waiting for the loop, which can wait.
    submits: usize,
    /// `rb.ui.agent.steer` calls waiting for the loop, oldest first.
    steers: std::collections::VecDeque<(String, String)>,
    /// `rb.ui.ipc.send` calls waiting for the loop, oldest first.
    ipc_requests: std::collections::VecDeque<(rb_ipc::ClientRequest, Option<crate::lua::IpcClaim>)>,
    /// `rb.ui.session.resume` calls waiting for the loop, oldest first.
    session_resumes: std::collections::VecDeque<(String, Option<String>)>,
    /// `rb.ui.session.attach` calls waiting for the loop, oldest first.
    session_attaches: std::collections::VecDeque<String>,
    /// `rb.ui.session.focus` calls waiting for the loop, oldest first.
    focus_changes: std::collections::VecDeque<Option<String>>,
    /// The `claim_error` functions of requests that are out, oldest first.
    error_claims: std::collections::VecDeque<crate::lua::IpcClaim>,
    /// `rb.ui.agent.resume` calls waiting for the loop, oldest first.
    resumes: std::collections::VecDeque<(String, String)>,
    /// `rb.ui.agent.apply` calls waiting for the loop, oldest first: the
    /// child, the asked paths and whether to discard instead of applying.
    applies: std::collections::VecDeque<(String, Option<Vec<String>>, bool)>,
    /// `rb.ui.agent.changes` calls waiting for the loop, oldest first.
    changes_lists: std::collections::VecDeque<String>,
    /// `rb.ui.question.answer` and `decline` calls waiting for the loop,
    /// oldest first: the id, the choice and the values.
    answers: std::collections::VecDeque<QueuedAnswer>,
    /// `rb.ui.agent.open` and `back` calls waiting for the loop.
    agent_nav: std::collections::VecDeque<String>,
    /// When `rb.ui.request_redraw_after` wants the next frame.
    redraw_at: Option<Instant>,
    /// A mouse callback asked to quit (a command result the key path
    /// carries as `LoopControl::Exit`; the mouse path returns a bool).
    pub(super) exit: bool,
    /// `rb.ui.action.run` calls waiting for the loop, oldest first.
    actions: std::collections::VecDeque<String>,
    /// `rb.ui.approval.answer` calls waiting for the loop, oldest first.
    approval_answers: std::collections::VecDeque<(String, crate::lua::AnswerSpec)>,
    /// Failures already put in the diagnostics, so a handler that fails at
    /// every frame says so once.
    reported: HashSet<String>,
    /// The msg layer's claim handler is running. A notice it raises on the
    /// way (a failure of its own, most often) must not re-enter it.
    pub(super) claim_busy: bool,
    /// Notices found before the loop runs, shown when it starts: what
    /// loading the UI's files found.
    startup_notices: Vec<HostNotice>,
    /// Whether the terminal window has focus. True until it says otherwise.
    pub focused: bool,
    /// Memory-only runtimes must not start capture or provider pipelines.
    pub isolated: bool,
    /// The loop runs, so a handler is heard.
    running: bool,
    /// The VM that holds the handlers has heard `ui.ready`.
    ready_announced: bool,
    seen: Seen,
    desktop: DesktopSink,
    /// The terminal is tmux, whose pass-through wraps a notification.
    in_tmux: bool,
    /// The last answer of a completion source, for the popup that asks at
    /// every frame.
    completion: std::sync::Mutex<Option<CompletionCache>>,
    /// Failures found where nothing can be reported from, until the loop
    /// takes them up.
    failures: std::sync::Mutex<Vec<(String, String, String)>>,
    /// What `rb.ui.transcript.load_earlier` asked of the daemon.
    pub(super) earlier: super::earlier::EarlierLoad,
    /// What the picker context's long parts were last built from, so
    /// [`publish_input`](TuiRuntime::publish_input) rebuilds a part only
    /// when its source moved: the model list and the provider list, each
    /// with the scalars beside it.
    picker_parts: PickerParts,
    /// The files the UI VM was built from.
    stamp: crate::lua::ConfigStamp,
    /// The stale marker is up. It stays until a build replaces the VM.
    config_hint: Option<&'static str>,
    /// A chord is started and the key hints wait for its next key.
    pub(super) key_hint: KeyHint,
    /// How many `/name` command results are running inside one another.
    pub(super) command_depth: u8,
    /// The command line the owner just submitted from the input box, for
    /// the owner-only commands (`/selfdev`, `/swap`): a line a Lua callback
    /// runs is never one of these.
    pub(super) owner_line: Option<String>,
    /// A key event is being handled and no Lua ran for it yet: a submit now
    /// is the key's own built-in action, the owner's.
    pub(super) key_event: bool,
    /// Lua wrote the input box (`rb.ui.input.set`, `insert`) since it was
    /// last empty: a line in it is not one the owner typed.
    pub(super) lua_wrote_input: bool,
    /// The key being handled came while the hints were up.
    pub(super) hints_were_up: bool,
    /// A headless UI keeps no real time: its clock stands still until a spec
    /// moves it.
    frozen_now: Option<Instant>,
    /// The `rb.ui.win` windows and the focus stack.
    pub(super) windows: super::windows::Windows,
    /// When the earliest `rb.ui.defer` timer is due.
    pub(super) timer_due: Option<Instant>,
    /// Timer callbacks are running: a timer they start waits a frame.
    pub(super) in_timers: bool,
    /// The cursor of the focused panel's active `input` field, as this
    /// frame's panels drew it.
    pub(super) panel_field_cursor: Option<ratatui::layout::Position>,
}

/// The key hints. `due` is set while a chord waits and the hints are not yet
/// up, and `shown` once `keys.pending` went out. Both idle costs one check.
#[derive(Default)]
pub(super) struct KeyHint {
    pub(super) due: Option<Instant>,
    pub(super) shown: bool,
    /// When a chord whose hints are not up is dropped, as the buffer drops it.
    expire: Option<Instant>,
    /// The mode, focus and window the chord started in.
    started_in: Option<(String, Option<String>, Option<crate::win_geometry::WinId>)>,
    /// The window whose keys the chord is typed in.
    pub(super) window: Option<crate::win_geometry::WinId>,
}

impl KeyHint {
    pub fn is_active(&self) -> bool {
        self.due.is_some() || self.shown || self.expire.is_some()
    }
}

struct CompletionCache {
    key: String,
    at: Instant,
    values: Vec<String>,
}

/// How long the last answer of a completion source stands for the same
/// question.
const COMPLETION_TTL: Duration = Duration::from_secs(1);

/// The most actions one pass of the loop runs when they keep queuing each
/// other.
const MAX_ACTIONS_PER_PUMP: usize = 64;

impl LuaUi {
    /// The answers `rb.ui.question` queued, taken: the question card's key
    /// path sends the answer its driver queued with the key, not at the
    /// loop's next pump.
    pub(super) fn take_answers(&mut self) -> Vec<TakenAnswer> {
        std::mem::take(&mut self.answers)
            .into_iter()
            .map(|answer| (answer.id, answer.choice, answer.values))
            .collect()
    }

    pub fn isolated() -> Self {
        let mut ui = Self::new();
        ui.isolated = true;
        ui.frozen_now = Some(Instant::now());
        ui.desktop = Box::new(|_| {});
        ui
    }

    pub fn new() -> Self {
        Self {
            overlays: Vec::new(),
            overlay_seq: 0,
            picker_hosts: HashMap::new(),
            picker_previews: HashSet::new(),
            picker_parts: Default::default(),
            toasts: Vec::new(),
            submits: 0,
            steers: Default::default(),
            ipc_requests: Default::default(),
            session_resumes: Default::default(),
            session_attaches: Default::default(),
            focus_changes: Default::default(),
            error_claims: Default::default(),
            resumes: Default::default(),
            applies: Default::default(),
            changes_lists: Default::default(),
            answers: Default::default(),
            agent_nav: Default::default(),
            redraw_at: None,
            exit: false,
            actions: Default::default(),
            approval_answers: Default::default(),
            reported: HashSet::new(),
            claim_busy: false,
            startup_notices: Vec::new(),
            focused: true,
            isolated: false,
            running: false,
            ready_announced: false,
            seen: Seen::default(),
            in_tmux: std::env::var_os("TMUX").is_some(),
            completion: std::sync::Mutex::new(None),
            failures: std::sync::Mutex::new(Vec::new()),
            earlier: Default::default(),
            stamp: Default::default(),
            config_hint: None,
            key_hint: KeyHint::default(),
            frozen_now: None,
            command_depth: 0,
            owner_line: None,
            key_event: false,
            lua_wrote_input: false,
            hints_were_up: false,
            windows: Default::default(),
            timer_due: None,
            in_timers: false,
            panel_field_cursor: None,
            #[cfg(test)]
            desktop: Box::new(|_| {}),
            #[cfg(not(test))]
            desktop: Box::new(|bytes| {
                use std::io::Write;
                let mut out = std::io::stdout().lock();
                let _ = out.write_all(bytes);
                let _ = out.flush();
            }),
        }
    }

    /// The files the UI VM now running was built from. A fresh build takes
    /// the marker down.
    pub fn set_stamp(mut self, stamp: crate::lua::ConfigStamp) -> Self {
        self.stamp = stamp;
        self.config_hint = None;
        self
    }

    /// [`LuaUi::set_stamp`] for the VM a rebuild just made.
    pub fn take_stamp(&mut self, stamp: crate::lua::ConfigStamp) {
        self.stamp = stamp;
        self.config_hint = None;
    }

    /// The UI VM was built again: what pointed into the old one is gone.
    pub fn host_replaced(&mut self) {
        self.overlays.clear();
        // The new VM's registries are empty, so every part of the picker
        // context is built again rather than held as unchanged.
        self.picker_parts = Default::default();
        self.picker_hosts.clear();
        self.picker_previews.clear();
        self.submits = 0;
        self.steers.clear();
        self.ipc_requests.clear();
        self.session_resumes.clear();
        self.session_attaches.clear();
        self.focus_changes.clear();
        self.error_claims.clear();
        self.resumes.clear();
        self.applies.clear();
        self.changes_lists.clear();
        self.answers.clear();
        self.agent_nav.clear();
        self.actions.clear();
        self.reported.clear();
        self.claim_busy = false;
        self.seen.turn_running = false;
        self.ready_announced = false;
        self.windows.reset();
        self.timer_due = None;
    }

    #[cfg(test)]
    pub fn listen_for_desktop_notifications(&mut self) -> std::sync::mpsc::Receiver<Vec<u8>> {
        let (tx, rx) = std::sync::mpsc::channel();
        let tx = std::sync::Mutex::new(tx);
        self.in_tmux = false;
        self.desktop = Box::new(move |bytes| {
            let _ = tx.lock().unwrap().send(bytes.to_vec());
        });
        rx
    }

    /// What a completion source answers for `key`, asking `ask` when the last
    /// answer is for another question or a second old. A failure is kept for
    /// the loop to report and counts as an answer of nothing.
    pub fn completion(
        &self,
        key: &str,
        owner: &str,
        ask: impl FnOnce() -> Result<Vec<String>>,
    ) -> Vec<String> {
        if let Ok(cache) = self.completion.lock()
            && let Some(cache) = cache.as_ref()
            && cache.key == key
            && cache.at.elapsed() < COMPLETION_TTL
        {
            return cache.values.clone();
        }
        let values = match ask() {
            Ok(values) => values,
            Err(e) => {
                if let Ok(mut failures) = self.failures.lock() {
                    failures.push((
                        owner.to_string(),
                        "completion source".to_string(),
                        e.to_string(),
                    ));
                }
                Vec::new()
            }
        };
        if let Ok(mut cache) = self.completion.lock() {
            *cache = Some(CompletionCache {
                key: key.to_string(),
                at: Instant::now(),
                values: values.clone(),
            });
        }
        values
    }

    /// Whether a picker that owns the whole screen's keys is open: one that
    /// paints its own box. A `render = "nodes"` picker takes keys through
    /// the window that hosts its nodes instead, so it does not park them.
    pub fn overlay_open(&self) -> bool {
        self.overlays
            .iter()
            .any(|o| o.spec.render == PickerRender::Native)
    }

    /// Stop the UI's clock, as a headless UI has it, for a test to move.
    #[cfg(test)]
    pub fn freeze_clock(&mut self) {
        self.frozen_now = Some(Instant::now());
    }

    /// Whether a toast is on screen.
    pub fn has_toasts(&self) -> bool {
        !self.toasts.is_empty()
    }

    #[cfg(test)]
    pub fn toast_texts(&self) -> Vec<String> {
        self.toasts.iter().map(|t| t.toast.text.clone()).collect()
    }

    /// Keep a notice for the loop, for what was found before it could show
    /// anything.
    pub fn queue_startup_notice(&mut self, notice: HostNotice) {
        self.startup_notices.push(notice);
    }

    /// When the loop should wake for the UI's own timers: a picker's pause
    /// over, a toast to take down.
    pub fn next_wake(&self) -> Option<Instant> {
        let picker = self
            .overlays
            .iter()
            .filter_map(|p| p.refresh_at.into_iter().chain(p.highlight_due).min());
        let picker = picker.chain(self.key_hint.due).chain(self.key_hint.expire);
        let toasts = self.toasts.iter().map(|t| t.expires);
        // A failed request for earlier messages goes again on a later frame.
        let retry = self.earlier.retry_at();
        picker
            .chain(toasts)
            .chain(retry)
            .chain(self.redraw_at)
            .chain(self.windows.next_wake())
            .chain(self.timer_due)
            .min()
    }
}

/// What a server event is besides itself, for the handlers of the events of
/// lua-api 3.6.
pub(super) enum AlsoIs {
    Message(rb_ipc::TranscriptMessage),
    Opened {
        session_id: String,
        attached: bool,
    },
    Approval,
    Notice {
        text: String,
        level: &'static str,
    },
    /// A payload of a plugin's daemon half (`plugin.event`).
    Plugin {
        plugin: String,
        name: String,
        payload: Json,
    },
}

/// The run rows `rb.ui.agent.list` returns: oldest first, each with its
/// `id`.
fn agent_rows(rows: &BTreeMap<String, Json>) -> Vec<Json> {
    let mut rows: Vec<Json> = rows
        .iter()
        .map(|(id, run)| {
            let mut run = run.clone();
            run["id"] = json!(id);
            run
        })
        .collect();
    rows.sort_by(|a, b| {
        let key = |row: &Json| {
            (
                row["started_at"].as_u64(),
                row["run_id"].as_str().map(str::to_string),
            )
        };
        key(a).cmp(&key(b))
    });
    rows
}

/// Whether the mirrored `row` still shows `run`.
fn agent_row_matches(row: &Json, run: &Json) -> bool {
    let (Some(row), Some(run)) = (row.as_object(), run.as_object()) else {
        return false;
    };
    row.len() == run.len() + 1 && run.iter().all(|(key, value)| row.get(key) == Some(value))
}

/// What taking up the effects asks of the loop.
pub(super) struct Pumped {
    pub changed: bool,
    pub control: LoopControl,
}

impl TuiRuntime {
    pub(super) fn lua_overlay_open(&self) -> bool {
        self.lua_ui.overlay_open()
    }

    // ---- effects ---------------------------------------------------------

    /// Take up what Lua asked for since the last time, except sending the
    /// input, which waits for the loop. True when something on screen
    /// changed.
    pub(super) fn sync_effects(&mut self) -> bool {
        let mut changed = false;
        for effect in self.lua.registries.effects.drain() {
            match effect {
                UiEffect::RequestRedraw => changed = true,
                UiEffect::RedrawAfter(ms) => {
                    let at = self.ui_now() + std::time::Duration::from_millis(ms);
                    self.lua_ui.redraw_at = Some(self.lua_ui.redraw_at.map_or(at, |t| t.min(at)));
                }
                UiEffect::InputSet { text, cursor } => {
                    self.lua_ui.lua_wrote_input = !text.is_empty();
                    self.surface.input.text = text;
                    self.surface.input.cursor = cursor;
                    self.prune_images();
                    // The buffer was replaced: any selection is gone. A
                    // caller that wants one selects again after the set.
                    self.surface.input.selection = None;
                    self.surface.autocomplete_selected = 0;
                    self.surface.autocomplete_dismissed = None;
                    changed = true;
                }
                UiEffect::InputInsert(text) => {
                    self.lua_ui.lua_wrote_input |= !text.is_empty();
                    let input = &mut self.surface.input;
                    let mut at = input.cursor.min(input.text.len());
                    while !input.text.is_char_boundary(at) {
                        at -= 1;
                    }
                    input.text.insert_str(at, &text);
                    input.cursor = at + text.len();
                    input.selection = None;
                    self.prune_images();
                    self.surface.autocomplete_selected = 0;
                    changed = true;
                }
                UiEffect::InputSelect(selection) => {
                    self.surface.input.selection = selection;
                    changed = true;
                }
                UiEffect::InputSubmit => self.lua_ui.submits += 1,
                UiEffect::Steer { child_id, message } => {
                    self.lua_ui.steers.push_back((child_id, message));
                }
                // The daemon answers, so the loop sends it.
                UiEffect::SendIpc(request, claim) => {
                    self.lua_ui.ipc_requests.push_back((request, claim));
                }
                UiEffect::ResumeSession(id, message) => {
                    self.lua_ui.session_resumes.push_back((id, message))
                }
                UiEffect::AttachSession(id) => self.lua_ui.session_attaches.push_back(id),
                UiEffect::FocusChild(child) => self.lua_ui.focus_changes.push_back(child),
                UiEffect::Resume { child_id, message } => {
                    self.lua_ui.resumes.push_back((child_id, message));
                }
                UiEffect::ApplyChild {
                    child_id,
                    paths,
                    discard,
                } => {
                    self.lua_ui.applies.push_back((child_id, paths, discard));
                }
                UiEffect::ListChildChanges { child_id } => {
                    self.lua_ui.changes_lists.push_back(child_id);
                }
                UiEffect::AnswerQuestion { id, choice, values } => {
                    self.lua_ui
                        .answers
                        .push_back(QueuedAnswer { id, choice, values });
                }
                UiEffect::AgentNav(name) => self.lua_ui.agent_nav.push_back(name),
                UiEffect::Focus(panel) => {
                    self.focus_panel(panel);
                    self.reset_chord();
                    changed = true;
                }
                UiEffect::RunAction(name) => self.lua_ui.actions.push_back(name),
                UiEffect::LoadEarlier => self.lua_ui.earlier.wanted = true,
                UiEffect::Report(block) => {
                    self.report_block(block);
                    changed = true;
                }
                UiEffect::Notify(toast) => changed |= self.host_notice(HostNotice::notify(toast)),
                // The loop takes it at its top, like an editor a key asked
                // for: the editor needs the terminal and the event stream.
                UiEffect::EditFile(path) => {
                    self.request_editor(super::editor::EditorJob::File(path))
                }
                UiEffect::DesktopNotify { text, title } => {
                    self.desktop_notify(&text, title.as_deref())
                }
                UiEffect::OpenPicker(spec) => {
                    self.open_overlay(*spec);
                    changed = true;
                }
                UiEffect::ClosePicker { id } => {
                    changed |= self.close_overlay(id.as_deref());
                }
                UiEffect::RefreshPicker {
                    id,
                    items,
                    selected,
                    group,
                } => {
                    self.refresh_overlay_items(&id, items, selected, group.as_deref());
                    changed = true;
                }
                effect @ (UiEffect::WinOpen(_)
                | UiEffect::WinUpdate(_)
                | UiEffect::WinShow { .. }
                | UiEffect::WinFocus(_)
                | UiEffect::WinClose(_)
                | UiEffect::WinRedraw(_)) => changed |= self.apply_win_effect(effect),
                // An answer sends to the daemon, so the loop takes it; the
                // other three are the card's own keys, applied at once.
                UiEffect::ApprovalAnswer { id, spec } => {
                    self.lua_ui.approval_answers.push_back((id, spec))
                }
                // The edit the card's own editor would have made: the input
                // becomes the caller's version, the call is edited, and the
                // grants described the original arguments only.
                UiEffect::ApprovalEdit { id, args } => {
                    if let Some(item) = self.snapshot.approval.batch.first_mut()
                        && item.approval_id == id
                    {
                        item.args = args;
                        item.edited = true;
                        item.grants = None;
                        changed = true;
                    }
                }
                UiEffect::ApprovalExpand => {
                    if !self.snapshot.approval.batch.is_empty() {
                        self.surface.approval_expanded = !self.surface.approval_expanded;
                        changed = true;
                    }
                }
                UiEffect::ApprovalCycleGrant => {
                    if !self.snapshot.approval.batch.is_empty() {
                        self.cycle_approval_grant();
                        changed = true;
                    }
                }
                // `card.close()`: a replaced card hands this one card back
                // to the native one. The next frame sees the mark — the
                // replacement's `hide` fires, the native card draws it
                // again — and a batch that moves on clears the mark.
                UiEffect::ApprovalCardClose { id } => {
                    if self
                        .snapshot
                        .approval
                        .batch
                        .first()
                        .is_some_and(|item| item.approval_id == id)
                    {
                        self.surface.approval_card_declined = Some(id);
                        changed = true;
                    }
                }
            }
        }
        self.arm_timers();
        self.settle_focus();
        changed
    }

    /// Put the input buffer where `rb.ui.input.get` reads it.
    pub(super) fn publish_input(&mut self) {
        let Ok(mut mirror) = self.lua.registries.input.lock() else {
            return;
        };
        if mirror.text != self.surface.input.text {
            // The buffer changed outside Lua (a key, a paste, a submit). A
            // selection made on the old text no longer points anywhere.
            self.surface.input.selection = None;
            mirror.text.clone_from(&self.surface.input.text);
        }
        mirror.browsing_history = self.surface.input.history.is_navigating()
            && (self.snapshot.observation.is_some() || self.surface.attachments.is_empty());
        mirror.cursor = self.surface.input.cursor;
        mirror.selection = self.surface.input.selection;
        drop(mirror);
        let version = self.diagnostics.version();
        if let Ok(mut view) = self.lua.registries.diagnostics_view.lock()
            && (view.0 != version || view.1.is_null())
        {
            *view = (version, self.diagnostics.serialized().clone());
        }
        self.lua.registries.input_width.store(
            self.input_wrap_width(),
            std::sync::atomic::Ordering::Relaxed,
        );
        // The context `rb.ui.pickers.open` fills an opts table from: the
        // session on screen and each built-in picker's own fields. Each long
        // part is shared behind an `Arc` and rebuilt only when what it was
        // built from moved — the list it holds, or a scalar beside it — so an
        // idle keystroke copies none of the lists. The input line is never
        // part of it.
        if let Ok(mut picker_ctx) = self.lua.registries.picker_ctx.lock() {
            let parts = &mut self.lua_ui.picker_parts;
            let snapshot = &self.snapshot;
            let (session_id, working_dir) =
                (snapshot.session_id.clone(), snapshot.working_dir.clone());
            if picker_ctx.session_id != session_id || picker_ctx.working_dir != working_dir {
                picker_ctx.session_id = session_id.clone();
                picker_ctx.working_dir = working_dir;
                picker_ctx.session = Arc::new(json!({ "current_session_id": session_id }));
            }
            let moved = !parts.model.as_ref().is_some_and(|seen| {
                seen.models == snapshot.model.models
                    && seen.details == snapshot.model.details
                    && seen.current == snapshot.model.current
                    && seen.provider == snapshot.provider.current
                    && seen.window == snapshot.model.context_window
            });
            if moved {
                let part = ModelPart {
                    models: snapshot.model.models.clone(),
                    details: snapshot.model.details.clone(),
                    current: snapshot.model.current.clone(),
                    provider: snapshot.provider.current.clone(),
                    window: snapshot.model.context_window,
                };
                picker_ctx.model = Arc::new(json!({
                    "models": part.models,
                    "details": part.details,
                    "current": part.current,
                    "current_provider": part.provider,
                    "context_window": part.window,
                }));
                parts.model = Some(part);
            }
            let current = snapshot.provider.current.clone();
            let providers = &snapshot.provider.providers;
            if !parts
                .provider
                .as_ref()
                .is_some_and(|(seen, at)| seen == providers && *at == current)
            {
                parts.provider = Some((providers.clone(), current.clone()));
                picker_ctx.provider = Arc::new(json!({
                    "providers": providers, "current": current,
                }));
            }
        }
        if let Ok(mut agents) = self.lua.registries.agents.lock() {
            let rows = &self.snapshot.runs.by_id;
            let same = agents.len() == rows.len()
                && agents.iter().all(|row| {
                    row["run_id"]
                        .as_str()
                        .is_some_and(|id| rows.contains_key(id))
                })
                && agents.iter().all(|row| {
                    row["run_id"]
                        .as_str()
                        .and_then(|id| rows.get(id))
                        .is_some_and(|run| agent_row_matches(row, run))
                });
            if !same {
                *agents = agent_rows(rows);
            }
        }
        if let Ok(mut live) = self.lua.registries.live.lock() {
            let focus = self
                .snapshot
                .observation
                .as_ref()
                .map(|o| o.child_session_id.as_str());
            let same = live.session_id == self.snapshot.session_id
                && live.focus.as_deref() == focus
                && live.you == self.snapshot.live.you
                && live.clients == self.snapshot.live.clients
                && live.children == self.snapshot.live.children;
            if !same {
                *live = crate::lua::LiveTree {
                    session_id: self.snapshot.session_id.clone(),
                    focus: focus.map(str::to_string),
                    you: self.snapshot.live.you,
                    clients: self.snapshot.live.clients.clone(),
                    children: self.snapshot.live.children.clone(),
                };
            }
        }
        if let Ok(mut questions) = self.lua.registries.questions.lock() {
            // The vm is fixed by its question, so matching ids and defaults
            // say the table is whole without building it again.
            let same = questions.entries.len() == self.snapshot.questions.len()
                && questions
                    .entries
                    .iter()
                    .zip(self.snapshot.questions.iter())
                    .all(|(entry, question)| {
                        entry.id == question.id && entry.default == question.default
                    });
            if !same {
                *questions = crate::runtime::QuestionTable::of(&self.snapshot.questions);
            }
        }
        self.publish_approvals();
    }

    /// What the runtime does before it calls into Lua: apply what the last
    /// call asked for, so this one meets the result, and refresh what Lua
    /// reads.
    pub(super) fn before_lua(&mut self) {
        // What happens after Lua ran is not the key's own action.
        self.lua_ui.key_event = false;
        self.sync_effects();
        self.publish_input();
    }

    /// Take up the effects and send the input Lua asked to send.
    pub(super) async fn pump_ui_effects(&mut self) -> Result<Pumped> {
        // Submits and actions Lua queued run from here: never a key's own.
        self.lua_ui.key_event = false;
        let mut changed = self.sync_effects();
        let failures: Vec<_> = self
            .lua_ui
            .failures
            .lock()
            .map(|mut failures| std::mem::take(&mut *failures))
            .unwrap_or_default();
        for (owner, what, message) in failures {
            self.report_callback_error(&owner, &what, &message);
        }
        // Handler failures a binding ran into (`rb.ui.mention.collect`
        // asking the sources): the binding could not report them itself.
        let handler_failures: Vec<_> = self
            .lua
            .registries
            .handler_failures
            .lock()
            .map(|mut failures| std::mem::take(&mut *failures))
            .unwrap_or_default();
        self.report_handler_errors(handler_failures);
        let mut control = LoopControl::Continue;
        while self.lua_ui.submits > 0 {
            self.lua_ui.submits -= 1;
            self.publish_input();
            control = self
                .dispatch_action(UiAction::Input(InputAction::Submit))
                .await?;
            changed = true;
            if control == LoopControl::Exit {
                break;
            }
        }
        while let Some((child_id, message)) = self.lua_ui.steers.pop_front() {
            if self.send_child_steer(&child_id, &message).await? {
                changed = true;
            }
        }
        // An answer a Lua card gave: the front card only, so a card left
        // behind by a redraw cannot be answered twice.
        while let Some((id, answer)) = self.lua_ui.approval_answers.pop_front() {
            self.answer_approval_from_code(&id, answer).await?;
            changed = true;
        }
        while let Some((child_id, message)) = self.lua_ui.resumes.pop_front() {
            if self.send_child_resume(&child_id, &message).await? {
                changed = true;
            }
        }
        // A request Lua queued through `rb.ui.ipc.send`. The reply and the
        // events it causes reach the `server.event` handlers.
        while let Some((request, claim)) = self.lua_ui.ipc_requests.pop_front() {
            if let Err(e) = self.client.send(request).await {
                self.report_callback_error("host", "rb.ui.ipc.send", &e.to_string());
            } else if let Some(claim) = claim {
                // One claim stands per request name: a newer send replaces
                // the one that was waiting.
                self.lua_ui.error_claims.retain(|c| c.name != claim.name);
                self.lua_ui.error_claims.push_back(claim);
            }
        }
        while let Some((session_id, message)) = self.lua_ui.session_resumes.pop_front() {
            let result = if message.is_some() {
                self.resume_at(session_id, message).await
            } else {
                self.resume_session(session_id).await
            };
            if let Err(e) = result {
                self.report_callback_error("host", "rb.ui.session.resume", &e.to_string());
            }
            changed = true;
        }
        while let Some(session_id) = self.lua_ui.session_attaches.pop_front() {
            if let Err(e) = self.attach_session(session_id).await {
                self.report_callback_error("host", "rb.ui.session.attach", &e.to_string());
            }
            changed = true;
        }
        while let Some(child) = self.lua_ui.focus_changes.pop_front() {
            if let Err(e) = self.focus_child(child).await {
                self.report_callback_error("host", "rb.ui.session.focus", &e.to_string());
            }
            changed = true;
        }
        while let Some((child_id, paths, discard)) = self.lua_ui.applies.pop_front() {
            if self.send_child_apply(&child_id, paths, discard).await? {
                changed = true;
            }
        }
        while let Some(child_id) = self.lua_ui.changes_lists.pop_front() {
            if self.send_child_changes(&child_id).await? {
                changed = true;
            }
        }
        while let Some(answer) = self.lua_ui.answers.pop_front() {
            self.send_answer(&answer.id, &answer.choice, answer.values)
                .await?;
            changed = true;
        }
        while let Some(name) = self.lua_ui.agent_nav.pop_front() {
            let (next, action) = self
                .apply_command_result(crate::lua::CommandResult::UiAction(name))
                .await?;
            control = next;
            if let Some(action) = action {
                control = self.dispatch_action(action).await?;
            }
            changed = true;
            if control != LoopControl::Continue {
                break;
            }
        }
        let mut ran = 0;
        while control == LoopControl::Continue {
            // What the last action asked for, its own `run` calls included.
            changed |= self.sync_effects();
            let Some(name) = self.lua_ui.actions.pop_front() else {
                break;
            };
            if ran == MAX_ACTIONS_PER_PUMP {
                // An action that runs itself would never let the loop go.
                self.lua_ui.actions.clear();
                self.report_callback_error(
                    "host",
                    "rb.ui.action.run",
                    &format!("more than {MAX_ACTIONS_PER_PUMP} actions ran from one another, so the rest were dropped"),
                );
                break;
            }
            ran += 1;
            self.publish_input();
            control = self
                .dispatch_action(crate::lua::resolve_action(&name))
                .await?;
            changed = true;
        }
        if self.tick_lua_ui() {
            changed = true;
        }
        self.load_earlier().await;
        // Another client detached this one: the loop ends, and the reason is
        // printed once the terminal is back.
        if self.status.detached.is_some() {
            control = LoopControl::Exit;
        }
        Ok(Pumped { changed, control })
    }

    /// The UI's own timers: toasts that ran out, pickers whose pause is over.
    /// True when something changed.
    pub(super) fn tick_lua_ui(&mut self) -> bool {
        let now = self.ui_now();
        let before = self.lua_ui.toasts.len();
        self.lua_ui.toasts.retain(|t| t.expires > now);
        let mut changed = self.lua_ui.toasts.len() != before;
        if self.lua_ui.redraw_at.is_some_and(|at| at <= now) {
            self.lua_ui.redraw_at = None;
            changed = true;
        }
        // A retry that is due needs a frame: the panel that wants the
        // earlier messages asks while it draws.
        changed |= self.lua_ui.earlier.tick(now);
        changed |= self.tick_windows(now);
        let due: Vec<usize> = self
            .lua_ui
            .overlays
            .iter()
            .enumerate()
            .filter_map(|(i, p)| p.refresh_at.is_some_and(|at| at <= now).then_some(i))
            .collect();
        for index in due {
            self.refresh_picker(index);
            changed = true;
        }
        let highlight_due: Vec<usize> = self
            .lua_ui
            .overlays
            .iter()
            .enumerate()
            .filter_map(|(i, p)| p.highlight_due.is_some_and(|at| at <= now).then_some(i))
            .collect();
        for index in highlight_due {
            self.fire_highlight(index);
            changed = true;
        }
        let moved = self.lua_ui.key_hint.is_active()
            && self
                .lua_ui
                .key_hint
                .started_in
                .as_ref()
                .is_some_and(|(mode, focus, window)| {
                    *mode != self.surface.mode
                        || *focus != self.surface.focus
                        || *window != self.lua_ui.windows.focus.top_window()
                });
        if moved || self.lua_ui.key_hint.expire.is_some_and(|at| at <= now) {
            self.reset_chord();
            changed = true;
        }
        if self.lua_ui.key_hint.due.is_some_and(|at| at <= now) {
            self.lua_ui.key_hint.due = None;
            self.lua_ui.key_hint.expire = None;
            self.lua_ui.key_hint.shown = true;
            self.announce_pending_keys();
            changed = true;
        }
        changed
    }

    /// Take every picker's pause after a query change as over. A headless UI
    /// has no clock to wait on.
    pub(super) fn expire_picker_pauses(&mut self) {
        let now = self.ui_now();
        for picker in &mut self.lua_ui.overlays {
            if picker.refresh_at.is_some() {
                picker.refresh_at = Some(now);
            }
            if picker.highlight_due.is_some() {
                picker.highlight_due = Some(now);
            }
        }
        self.tick_lua_ui();
    }

    /// Tell the picker `index`'s `on_highlight` which entry the highlight
    /// rests on.
    fn fire_highlight(&mut self, index: usize) {
        let Some(picker) = self.lua_ui.overlays.get_mut(index) else {
            return;
        };
        picker.highlight_due = None;
        let Some(sent) = picker.highlighted() else {
            return;
        };
        if picker.highlight_sent == Some(sent) {
            return;
        }
        picker.highlight_sent = Some(sent);
        let Some(item) = picker.items.get(sent.1).cloned() else {
            return;
        };
        let (spec, query) = (picker.spec.clone(), picker.query.clone());
        self.before_lua();
        if let Err(e) = self.lua.call_picker_highlight(
            &spec,
            &item,
            &query,
            self.snapshot.session_id.as_deref(),
        ) {
            self.report_callback_error(
                &spec.owner,
                &format!("on_highlight of {}", spec.id),
                &e.to_string(),
            );
        }
    }

    /// A key is pressed and a chord waits for more: start the clock of the
    /// key hints, or when they are up already, update them.
    pub(super) fn chord_is_pending(&mut self) {
        let options = self
            .lua
            .registries
            .options
            .lock()
            .unwrap()
            .key_hints
            .clone();
        if !options.enabled {
            return;
        }
        // The window on top when the chord started, whoever takes it: the
        // chord dies when focus moves off it (`moved` in the tick).
        let top = self.lua_ui.windows.focus.top_window();
        let hint = &mut self.lua_ui.key_hint;
        hint.started_in = Some((self.surface.mode.clone(), self.surface.focus.clone(), top));
        if hint.shown {
            self.announce_pending_keys();
        } else {
            let now = self.ui_now();
            let hint = &mut self.lua_ui.key_hint;
            let delay = Duration::from_millis(options.delay_ms.into());
            hint.due = Some(now + delay);
            // Only a chord that dies before the hints would show needs the
            // clock: the hints keep the others alive.
            hint.expire = (delay > Duration::from_secs(1)).then(|| now + Duration::from_secs(1));
        }
    }

    /// Add a key to the chord being typed. Hints that list the prefix keep it
    /// from expiring.
    pub(super) fn push_chord(&mut self, chord: KeyChord) {
        let now = self.ui_now();
        let keep = self.lua_ui.key_hint.shown || self.lua_ui.hints_were_up;
        self.key_buf.push(chord, now, keep);
    }

    /// Drop the chord being typed: the buffer, the clock of the hints and the
    /// hints themselves.
    pub(super) fn reset_chord(&mut self) {
        self.key_buf.clear();
        self.lua_ui.key_hint.window = None;
        if !self.lua_ui.key_hint.is_active() {
            return;
        }
        let was_shown = std::mem::take(&mut self.lua_ui.key_hint).shown;
        if was_shown {
            self.fire_ui_event("keys.done", || json!({}));
        }
    }

    /// The next key came while the hints were up. `waiting` is whether the
    /// chord waits for more: the hints then show what follows now, and
    /// otherwise they are over.
    pub(super) fn chord_resolved(&mut self, waiting: bool) {
        if waiting {
            self.lua_ui.key_hint.due = None;
            self.lua_ui.key_hint.expire = None;
            self.lua_ui.key_hint.shown = true;
            self.announce_pending_keys();
        } else {
            self.fire_ui_event("keys.done", || json!({}));
        }
    }

    /// Tell the `keys.pending` handlers what can follow the keys typed.
    fn announce_pending_keys(&mut self) {
        let mut mode = self.surface.mode.clone();
        let mut context = self.surface.focus.clone();
        let typed = self.key_buf.as_slice().to_vec();
        if typed.is_empty() {
            self.lua_ui.key_hint = KeyHint::default();
            self.fire_ui_event("keys.done", || json!({}));
            return;
        }
        let window = self
            .lua_ui
            .key_hint
            .window
            .and_then(|id| self.window_continuations(id, &typed));
        let next = match window {
            Some((win_context, next)) => {
                mode = "window".to_string();
                context = Some(win_context);
                next
            }
            None => self.lua.registries.keymaps.lock().unwrap().continuations(
                &mode,
                context.as_deref(),
                &typed,
            ),
        };
        self.fire_ui_event("keys.pending", || {
            json!({
                "mode": mode,
                "context": context,
                "typed": typed.iter().map(|c| c.notation()).collect::<String>(),
                "next": next.iter().map(|n| json!({
                    "key": n.key,
                    "action": n.action,
                    "desc": n.desc,
                    "more": n.more,
                })).collect::<Vec<_>>(),
            })
        });
    }

    /// The UI's time: the real one, or a headless UI's own.
    pub(super) fn ui_now(&self) -> Instant {
        self.lua_ui.frozen_now.unwrap_or_else(Instant::now)
    }

    /// Let `ms` pass on a frozen clock.
    pub(super) fn advance_clocks(&mut self, ms: u64) {
        if let Some(now) = self.lua_ui.frozen_now.as_mut() {
            *now += Duration::from_millis(ms);
        }
        self.tick_lua_ui();
    }

    /// Say that a function a plugin handed over failed, once per distinct
    /// failure. The key is the message's first line: a Lua error carries
    /// its traceback on the lines below, and the same failure reached two
    /// ways (a source asked at an open and again per change of a query)
    /// differs only there.
    pub(super) fn report_callback_error(&mut self, owner: &str, what: &str, message: &str) {
        let headline = message.lines().next().unwrap_or("");
        let key = format!("{owner}\u{0}{what}\u{0}{headline}");
        if !self.lua_ui.reported.insert(key) {
            return;
        }
        self.diagnostics.push(UiDiagnostic {
            kind: UiDiagnosticKind::CallbackError,
            severity: UiDiagnosticSeverity::Error,
            message: format!("{what}: {message}"),
            source: Some(owner.to_string()),
            registry_id: None,
        });
        self.host_notice(HostNotice::callback_error(
            format!("{what}: {message}"),
            owner.to_string(),
        ));
    }

    pub(super) fn report_handler_errors(&mut self, errors: Vec<HandlerError>) {
        for error in errors {
            self.report_callback_error(
                &error.owner,
                &format!("handler of {}", error.event),
                &error.message,
            );
        }
    }

    // ---- notices and toasts ----------------------------------------------

    /// Show a host notice: to the msg layer's claim when one stands, and
    /// failing that the native toast, which is the fallback. Returns whether
    /// something on screen changed.
    pub(super) fn host_notice(&mut self, notice: HostNotice) -> bool {
        if self.deliver_msg_claim(&notice) {
            return false;
        }
        if !notice.toast_fallback {
            return false;
        }
        self.add_toast(Toast {
            text: notice.text,
            level: notice.level,
            timeout_ms: notice.timeout_ms,
            desktop: notice.desktop,
            source: notice.source,
        })
    }

    /// Hand the notice to the msg layer's claim, without a fallback: true
    /// when the claim took it and the caller shows nothing itself.
    pub(super) fn claim_notice(&mut self, notice: HostNotice) -> bool {
        self.deliver_msg_claim(&notice)
    }

    /// Hand the notice to the msg layer's claim (`rb.ui.msg_claim`). True
    /// when the claim took it. A handler that fails costs the claim nothing
    /// but this notice: the error is reported (the claim itself is busy, so
    /// it shows as the native toast) and the caller falls back.
    fn deliver_msg_claim(&mut self, notice: &HostNotice) -> bool {
        if self.lua_ui.claim_busy {
            return false;
        }
        let Some(claim) = self.lua.msg_claim() else {
            return false;
        };
        self.lua_ui.claim_busy = true;
        let outcome = self.lua.call_msg_claim(&claim, &notice.to_json());
        if let Err(e) = &outcome {
            self.report_callback_error(&claim.owner, "handler of rb.ui.msg_claim", &e.to_string());
        }
        self.lua_ui.claim_busy = false;
        outcome.is_ok()
    }

    pub(super) fn add_toast(&mut self, toast: Toast) -> bool {
        // On the UI's clock: a headless UI's toast lives as long as its
        // time says, not the machine's.
        let expires =
            self.ui_now() + Duration::from_millis(toast.timeout_ms.unwrap_or(DEFAULT_TOAST_MS));
        let desktop = toast.desktop.then(|| toast.text.clone());
        let known = self
            .lua_ui
            .toasts
            .iter_mut()
            .find(|t| t.toast.text == toast.text && t.toast.level == toast.level);
        let changed = match known {
            // The same words again keep the one on screen up.
            Some(known) => {
                known.expires = expires;
                false
            }
            None => {
                self.lua_ui.toasts.push(ToastState { toast, expires });
                if self.lua_ui.toasts.len() > MAX_TOASTS {
                    self.lua_ui.toasts.remove(0);
                }
                true
            }
        };
        if let Some(text) = desktop {
            self.desktop_notify(&text, None);
        }
        changed
    }

    /// The terminal notification the notify plugin is set to send: OSC 777
    /// unless its `terminal` option says another, or `off`. `title` names the
    /// sender (OSC 777 only); `rustbucket` when nobody did.
    fn desktop_notify(&mut self, text: &str, title: Option<&str>) {
        let method = self
            .lua
            .plugin_opts("notify")
            .and_then(|opts| {
                opts.get("terminal")
                    .and_then(|v| v.as_str().map(str::to_string))
            })
            .unwrap_or_else(|| "osc777".to_string());
        let in_tmux = self.lua_ui.in_tmux;
        if let Some(bytes) =
            terminal::notification_bytes(&method, title.unwrap_or("rustbucket"), text, in_tmux)
        {
            (self.lua_ui.desktop)(&bytes);
        }
    }

    // ---- overlays --------------------------------------------------------

    fn open_overlay(&mut self, spec: PickerSpec) {
        if self.lua_ui.overlays.len() >= MAX_OVERLAYS {
            let id = spec.id.clone();
            self.lua.forget_overlay(&id);
            self.report_callback_error(
                &spec.owner,
                "rb.ui.picker.open",
                &format!("{MAX_OVERLAYS} overlays are open already, so {id} was not opened"),
            );
            return;
        }
        self.lua.resolve_picker_options(&spec.id);
        let mut state = PickerState::new(spec);
        self.lua_ui.overlay_seq += 1;
        state.seq = self.lua_ui.overlay_seq;
        // The first session picker after `--resume --dangerous` is the
        // startup picker.
        if state.spec.id == "session" && self.launch_wait == LaunchWait::Picker(None) {
            self.launch_wait = LaunchWait::Picker(Some(state.seq));
        }
        self.lua_ui.overlays.push(state);
        let last = self.lua_ui.overlays.len() - 1;
        // The row hook decorates a fixed list once, where it loads.
        if let Some(picker) = self.lua_ui.overlays.get_mut(last) {
            let id = picker.spec.id.clone();
            let items: &mut Vec<PickerItem> = Arc::make_mut(&mut picker.items);
            self.lua
                .decorate_picker_rows(&id, items, &mut picker.row_cache);
        }
        self.refresh_picker(last);
    }

    /// Run a picker's `items` function for its query. A fixed list has
    /// nothing to run.
    fn refresh_picker(&mut self, index: usize) {
        let Some(picker) = self.lua_ui.overlays.get_mut(index) else {
            return;
        };
        picker.refresh_at = None;
        if !matches!(picker.spec.items, PickerItems::Query(_)) {
            return;
        }
        let (spec, query) = (picker.spec.clone(), picker.query.clone());
        let outcome = self.lua.call_picker_items(&spec, &query);
        let Some(picker) = self.lua_ui.overlays.get_mut(index) else {
            return;
        };
        match outcome {
            Ok(mut items) => {
                picker.error = None;
                let id = picker.spec.id.clone();
                self.lua
                    .decorate_picker_rows(&id, &mut items, &mut picker.row_cache);
                picker.replace_items(items);
            }
            Err(e) => {
                let message = e.to_string();
                picker.error = Some(message.clone());
                picker.replace_items(Vec::new());
                self.report_callback_error(&spec.owner, &format!("picker {}", spec.id), &message);
            }
        }
    }

    /// Replace the items of an open fixed-list picker
    /// (`rb.ui.picker.refresh`): the query stays, and the highlight stays
    /// on the entry whose `value` survived the swap (JSON equality) or
    /// clamps, unless the caller named the entry it moves to. A `group`
    /// replaces that one named group of the list, not the whole of it.
    fn refresh_overlay_items(
        &mut self,
        id: &str,
        items: Vec<PickerItem>,
        selected: Option<usize>,
        group: Option<&str>,
    ) {
        let Some(index) = self.lua_ui.overlays.iter().position(|o| o.spec.id == id) else {
            tracing::debug!("rb.ui.picker.refresh: no open picker {id:?}");
            return;
        };
        let (was_on, was_at) = {
            let picker = &self.lua_ui.overlays[index];
            (
                picker
                    .selected_index()
                    .and_then(|at| picker.items.get(at))
                    .map(|item| item.value.clone()),
                picker.selected,
            )
        };
        let mut items = items;
        if let Some(picker) = self.lua_ui.overlays.get_mut(index) {
            self.lua
                .decorate_picker_rows(id, &mut items, &mut picker.row_cache);
        }
        let Some(picker) = self.lua_ui.overlays.get_mut(index) else {
            return;
        };
        if !matches!(picker.spec.items, PickerItems::Fixed(_)) {
            // The binding refuses it; a queue built before the picker
            // changed shape is dropped here.
            return;
        }
        picker.preview = None;
        match group {
            Some(name) => picker.replace_group(name, items),
            None => {
                picker.groups = None;
                picker.replace_items(items);
            }
        }
        let named = selected.filter(|at| *at < picker.items.len());
        // The highlight follows the value it stood on wherever the new list
        // puts it; the caller's `selected` wins; and a value that went
        // leaves the cursor where it was, clamped to the list.
        let target = named.or_else(|| {
            was_on
                .as_ref()
                .and_then(|value| picker.items.iter().position(|item| &item.value == value))
        });
        picker.selected = match target {
            Some(at) => picker
                .shown
                .iter()
                .position(|shown| shown.index == at)
                .unwrap_or(0),
            None => was_at,
        }
        .min(picker.shown.len().saturating_sub(1));
        picker.schedule_highlight();
    }

    /// Close a picker: the one `id` names, or the top one.
    fn close_overlay(&mut self, id: Option<&str>) -> bool {
        let index = match id {
            Some(id) => self.lua_ui.overlays.iter().position(|o| o.spec.id == id),
            None => self.lua_ui.overlays.len().checked_sub(1),
        };
        let Some(index) = index else {
            return false;
        };
        self.finish_overlay(index, None);
        true
    }

    /// Take overlay `index` off the stack and tell its owner: a picker's
    /// `on_cancel` runs when the user cancels, with `ctx.reason` saying what
    /// cancelled it (`"cancel"` for Esc and Ctrl-c, `"backspace"` for
    /// Backspace on an empty query of a picker that asked for it).
    pub(super) fn finish_overlay(&mut self, index: usize, reason: Option<&'static str>) {
        let state = self.lua_ui.overlays.remove(index);
        self.publish_input();
        let (id, owner) = (state.spec.id.clone(), state.spec.owner.clone());
        if let Some(reason) = reason
            && let Some(callback) = state.spec.on_cancel.clone()
        {
            let query = vec![
                ("query", Json::String(state.query.clone())),
                ("reason", Json::String(reason.to_string())),
            ];
            if let Err(e) = self.lua.call_overlay_callback(&id, &callback, None, &query) {
                self.report_callback_error(&owner, &format!("{id} callback"), &e.to_string());
            }
        }
        // The startup picker was dismissed: the flag was for a pick.
        if matches!(self.launch_wait, LaunchWait::Picker(Some(seq)) if seq == state.seq) {
            self.launch_wait = LaunchWait::None;
        }
        self.lua.forget_overlay(&id);
    }

    // ---- keys ------------------------------------------------------------

    /// A key while an overlay is open. The top native overlay takes every
    /// key; a `render = "nodes"` picker takes them through its host window.
    pub(super) async fn handle_lua_overlay_key(&mut self, key: KeyEvent) -> Result<LoopControl> {
        self.before_lua();
        let Some(top) = self
            .lua_ui
            .overlays
            .iter()
            .rposition(|o| o.spec.render == PickerRender::Native)
        else {
            return Ok(LoopControl::Continue);
        };
        self.picker_key(top, key).await
    }

    pub(super) async fn picker_key(&mut self, index: usize, key: KeyEvent) -> Result<LoopControl> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let Some(chord) = key_event_to_chord(key) else {
            return Ok(LoopControl::Continue);
        };
        let picker = &mut self.lua_ui.overlays[index];
        let page = 10;
        let mut query_edited = false;
        match (chord.key.as_str(), ctrl) {
            ("esc", false) | ("c", true) => self.finish_overlay(index, Some("cancel")),
            ("enter", _) | ("tab", false) if !picker.spec.multi || chord.key == "enter" => {
                let tab = chord.key == "tab";
                if tab && picker.spec.on_tab.is_none() {
                    return Ok(LoopControl::Continue);
                }
                let chosen = picker.chosen();
                if chosen.is_empty() {
                    return Ok(LoopControl::Continue);
                }
                let (spec, query, picked_seq) =
                    (picker.spec.clone(), picker.query.clone(), picker.seq);
                // Gone before its function runs, so the function can open
                // another picker.
                self.lua_ui.overlays.remove(index);
                self.publish_input();
                if matches!(self.launch_wait, LaunchWait::Picker(Some(seq)) if seq == picked_seq) {
                    self.launch_wait = LaunchWait::Picked;
                }
                match self.lua.call_picker_select(
                    &spec,
                    &chosen,
                    &query,
                    self.snapshot.session_id.as_deref(),
                    tab,
                ) {
                    Ok(result) => {
                        let (_, deferred) = self.apply_command_result(result).await?;
                        if let Some(action) = deferred {
                            Box::pin(self.dispatch_action(action)).await?;
                        }
                    }
                    Err(e) => self.report_callback_error(
                        &spec.owner,
                        &format!("on_select of {}", spec.id),
                        &e.to_string(),
                    ),
                }
                self.lua.forget_overlay(&spec.id);
            }
            ("up", _) | ("p", true) | ("k", true) => picker.cycle(-1),
            ("down", _) | ("n", true) | ("j", true) => picker.cycle(1),
            ("pageup", _) => picker.move_by(-page),
            ("pagedown", _) => picker.move_by(page),
            ("home", _) => picker.selected = 0,
            ("end", _) => picker.selected = picker.shown.len().saturating_sub(1),
            ("tab", false) if picker.spec.multi => {
                if let Some(i) = picker.selected_index()
                    && !picker.marked.remove(&i)
                {
                    picker.marked.insert(i);
                }
                picker.move_by(1);
            }
            // The query is edited at its end with the editor the `input`
            // node and the main input share. A picker that asked for it
            // cancels on Backspace over an empty query, so the key does not
            // sit dead under the user's thumb.
            ("backspace", false)
                if picker.query.is_empty() && picker.spec.cancel_on_empty_backspace =>
            {
                self.finish_overlay(index, Some("backspace"));
            }
            ("backspace", false) | ("u", true) | ("w", true) => {
                use super::win_input::edit;
                let mut end = picker.query.len();
                let cut = match chord.key.as_str() {
                    "backspace" => edit::delete_before(&mut picker.query, &mut end),
                    "u" => edit::kill_to_line_start(&mut picker.query, &mut end),
                    _ => edit::delete_word_before(&mut picker.query, &mut end),
                };
                if cut {
                    picker.query_changed();
                    query_edited = true;
                }
            }
            _ => {
                // A key the picker claims for itself runs its callback
                // instead of joining the query: the way a hosted picker
                // offers a key of its own while it holds the keyboard.
                let notation = chord.notation();
                let bound = picker.spec.keys.get(&notation).cloned();
                if let Some(callback) = bound {
                    let (id, owner, query) = (
                        picker.spec.id.clone(),
                        picker.spec.owner.clone(),
                        picker.query.clone(),
                    );
                    let item = picker
                        .selected_index()
                        .and_then(|at| picker.items.get(at))
                        .cloned();
                    match self.lua.call_picker_key(
                        &id,
                        &callback,
                        self.snapshot.session_id.as_deref(),
                        &query,
                        item.as_ref(),
                    ) {
                        Ok(result) => {
                            let (_, deferred) = self.apply_command_result(result).await?;
                            if let Some(action) = deferred {
                                Box::pin(self.dispatch_action(action)).await?;
                            }
                        }
                        Err(e) => self.report_callback_error(
                            &owner,
                            &format!("key '{notation}' of {id}"),
                            &e.to_string(),
                        ),
                    }
                } else if let Some(c) = chord_to_char(&chord) {
                    picker.query.push(c);
                    picker.query_changed();
                    query_edited = true;
                }
            }
        }
        if query_edited {
            self.fire_picker_query(index);
        }
        if let Some(picker) = self.lua_ui.overlays.get_mut(index) {
            picker.schedule_highlight();
        }
        Ok(LoopControl::Continue)
    }

    /// A picker's `on_query`, once per change of its query: the picker that
    /// needs entries beyond its fixed list asks for them here and answers with
    /// `rb.ui.picker.refresh`. The filtering, ranking and highlights stay
    /// native, so this is the only Lua a keystroke can cost.
    fn fire_picker_query(&mut self, index: usize) {
        let Some(picker) = self.lua_ui.overlays.get(index) else {
            return;
        };
        let Some(callback) = picker.spec.on_query.clone() else {
            return;
        };
        let (id, owner, query) = (
            picker.spec.id.clone(),
            picker.spec.owner.clone(),
            picker.query.clone(),
        );
        if let Err(e) =
            self.lua
                .call_picker_query(&id, &callback, self.snapshot.session_id.as_deref(), &query)
        {
            self.report_callback_error(&owner, &format!("on_query of {id}"), &e.to_string());
        }
    }

    /// Pasted text while an overlay is open goes into a picker's query, as
    /// one line.
    pub(super) fn lua_overlay_paste(&mut self, text: &str) {
        let Some(index) = self.lua_ui.overlays.len().checked_sub(1) else {
            return;
        };
        self.picker_paste(index, text);
    }

    /// Pasted text into picker `index`'s query, as one line.
    pub(super) fn picker_paste(&mut self, index: usize, text: &str) {
        let edited = {
            let Some(picker) = self.lua_ui.overlays.get_mut(index) else {
                return;
            };
            if !picker.spec.paste {
                return;
            }
            // One query line: the newline a terminal paste carries at its
            // end (and any other control character) is not text to match
            // with. Trimmed at the ends, mapped to spaces within.
            let line: String = text
                .trim()
                .chars()
                .map(|c| if c.is_control() { ' ' } else { c })
                .collect();
            if line.is_empty() {
                false
            } else {
                picker.query.push_str(&line);
                picker.query_changed();
                true
            }
        };
        if edited {
            self.fire_picker_query(index);
        }
    }

    // ---- drawing ---------------------------------------------------------

    /// Draw the overlays from the bottom up, then the toasts. A
    /// `render = "nodes"` picker draws no box: its host window's
    /// `picker_query`, `picker_list` and `picker_preview` nodes paint it.
    pub(super) fn draw_lua_ui(&mut self, frame: &mut ratatui::Frame, area: Rect) {
        let styles = self.overlay_styles();
        for index in 0..self.lua_ui.overlays.len() {
            if self.lua_ui.overlays[index].spec.render == PickerRender::Native {
                self.draw_lua_picker(frame, area, index, &styles);
            }
        }
        self.draw_toasts(frame, area, &styles);
    }

    fn paint_node(&self, frame: &mut ratatui::Frame, bounds: Rect, area: Rect, node: RenderNode) {
        let themes = self.lua.registries.themes.lock().unwrap();
        let mut floats = Vec::new();
        render_node_collecting(node, frame, area, &themes, &mut floats);
        super::draw_floats(frame, bounds, &themes, &mut floats);
    }

    fn draw_lua_picker(
        &mut self,
        frame: &mut ratatui::Frame,
        area: Rect,
        index: usize,
        _styles: &OverlayStyles,
    ) {
        use ratatui::text::{Line, Span};
        use ratatui::widgets::Paragraph;
        use unicode_width::UnicodeWidthStr;

        let with_preview = self.lua_ui.overlays[index].spec.preview.is_some();
        let wide = if with_preview { 85 } else { 70 };
        let width = (area.width as usize * wide / 100)
            .clamp(40, if with_preview { 150 } else { 110 })
            .min(area.width as usize) as u16;
        let height = (area.height as usize * 65 / 100)
            .clamp(10, 32)
            .min(area.height as usize) as u16;
        let rect = centered(area, width, height);
        let spec = &self.lua_ui.overlays[index].spec;
        let title = spec.title.clone();
        let mut policy = spec
            .presentation
            .clone()
            .unwrap_or_else(|| self.lua.picker_presentation());
        // A compact box leaves the rest of the screen in view.
        {
            let rows = |limit: u16| policy.height.map_or(limit, |h| h.min(limit));
            match spec.placement {
                crate::lua::PickerPlacement::Center => {}
                crate::lua::PickerPlacement::Top => {
                    policy.top = Some(0);
                    policy.height = Some(rows(spec.max_height.unwrap_or(COMPACT_PICKER_ROWS)));
                }
                crate::lua::PickerPlacement::Bottom => {
                    policy.top = Some(100);
                    policy.height = Some(rows(spec.max_height.unwrap_or(COMPACT_PICKER_ROWS)));
                }
            }
            if spec.placement == crate::lua::PickerPlacement::Center
                && let Some(max) = spec.max_height
            {
                policy.height = Some(policy.height.map_or(max, |h| h.min(max)));
            }
        }
        let resolved_styles = self.picker_styles(&policy);
        let styles = &resolved_styles;
        let inner = super::overlay::picker_open(frame, rect, &title, styles, &policy);
        if inner.height < 4 || inner.width < 10 {
            return;
        }

        // The preview of the highlighted entry, from the cache while the
        // entry and the list are the ones it was made for.
        let show_preview = with_preview && inner.width >= 70;
        if show_preview {
            self.refresh_preview(index);
        }
        let picker = &self.lua_ui.overlays[index];

        let count = format!("{}/{}", picker.shown.len(), picker.items.len());
        let prompt_id = picker.spec.id.clone();
        let prefix = crate::text::ellipsize(
            &self.picker_prompt(&policy, &prompt_id),
            inner.width.saturating_sub(1) as usize,
        );
        let query_width = (inner.width as usize).saturating_sub(count.width() + 2 + prefix.width());
        let query = crate::text::ellipsize_start(&picker.query, query_width);
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(prefix.clone(), styles.prompt),
                Span::styled(pad_to(&query, query_width), styles.item),
                Span::styled(format!("  {count}"), styles.dim),
            ]))
            .style(styles.query),
            Rect { height: 1, ..inner },
        );
        super::inspection::cursor(
            super::inspection::CursorOwner::Screen,
            ratatui::layout::Position::new(
                (inner.x + prefix.width() as u16 + query.width() as u16)
                    .min(inner.right().saturating_sub(1)),
                inner.y,
            ),
            self.picker_cursor_style(),
        );

        let footer_keys: &[(&str, &str)] = if picker.spec.on_tab.is_some() {
            &[
                ("enter", "choose"),
                ("tab", "more"),
                ("\u{2191}\u{2193}", "move"),
                ("esc", "cancel"),
            ]
        } else if picker.spec.multi {
            &[
                ("enter", "choose"),
                ("tab", "mark"),
                ("\u{2191}\u{2193}", "move"),
                ("esc", "cancel"),
            ]
        } else {
            &[
                ("enter", "choose"),
                ("\u{2191}\u{2193}", "move"),
                ("esc", "cancel"),
            ]
        };
        frame.render_widget(
            Paragraph::new(if policy.show_help {
                hints(footer_keys, styles)
            } else {
                Line::default()
            }),
            Rect {
                y: inner.y + inner.height - 1,
                height: 1,
                ..inner
            },
        );

        let body = Rect {
            y: inner.y + 2,
            height: inner.height.saturating_sub(3),
            ..inner
        };
        let (list, preview_rect) = if show_preview {
            let list_width = body.width * 45 / 100;
            (
                Rect {
                    width: list_width,
                    ..body
                },
                Some(Rect {
                    x: body.x + list_width + 2,
                    width: body.width.saturating_sub(list_width + 2),
                    ..body
                }),
            )
        } else {
            (body, None)
        };

        let (columns, scrollbar_on) = self.with_picker_options(|options| {
            (
                options
                    .columns
                    .get(&picker.spec.id)
                    .cloned()
                    .unwrap_or_default(),
                options.scrollbar,
            )
        });
        let rows = super::picker_nodes::PickerRows {
            items: &picker.items,
            shown: &picker.shown,
            marked: &picker.marked,
            selected: picker.selected.min(picker.shown.len().saturating_sub(1)),
            multi: picker.spec.multi,
            show_icons: policy.show_icons,
            show_details: policy.show_details,
            columns: &columns,
        };
        let (total, start) = rows.window(&picker.query, list.height as usize);
        let bar = scrollbar_on && total > list.height as usize && list.width > 1;
        let list_body = Rect {
            width: list.width - u16::from(bar),
            ..list
        };
        {
            let themes = self.lua.registries.themes.lock().unwrap();
            frame.render_widget(
                rows.body(
                    &picker.query,
                    picker.error.as_deref(),
                    list.height as usize,
                    list_body.width,
                    styles,
                    &themes,
                ),
                list_body,
            );
        }
        if bar {
            super::overlay::paint_scrollbar(
                frame,
                list,
                false,
                super::overlay::ScrollSpan {
                    origin: super::overlay::ScrollOrigin::Top,
                    offset: start as u64,
                    total: total as u64,
                    viewport: list.height as u64,
                },
                &self.scrollbar_options(),
                styles.scrollbar,
                styles.scrollbar_thumb,
            );
        }

        if let Some(rect) = preview_rect {
            let node = match &picker.preview {
                Some(PreviewCache { node, .. }) => match node {
                    Ok(node) => Some((**node).clone()),
                    Err(e) => Some(component_error_node("preview", e)),
                },
                None => None,
            };
            if let Some(node) = node {
                // A rule between the list and the preview.
                for y in rect.y..rect.y + rect.height {
                    frame.render_widget(
                        Paragraph::new("\u{2502}").style(styles.border),
                        Rect {
                            x: rect.x - 2,
                            y,
                            width: 1,
                            height: 1,
                        },
                    );
                }
                self.paint_node(frame, area, rect, node);
            }
        }
    }

    /// Make the preview cache hold the highlighted entry's node.
    fn refresh_preview(&mut self, index: usize) {
        let Some(picker) = self.lua_ui.overlays.get(index) else {
            return;
        };
        let Some(item_index) = picker.selected_index() else {
            return;
        };
        if picker
            .preview
            .as_ref()
            .is_some_and(|p| p.index == item_index && p.generation == picker.generation)
        {
            return;
        }
        let (spec, item, generation) = (
            picker.spec.clone(),
            picker.items[item_index].clone(),
            picker.generation,
        );
        let node = self
            .lua
            .call_picker_preview(&spec, &item)
            .map(Arc::new)
            .map_err(|e| e.to_string());
        if let Err(message) = &node {
            let message = message.clone();
            self.report_callback_error(&spec.owner, &format!("preview of {}", spec.id), &message);
        }
        if let Some(picker) = self.lua_ui.overlays.get_mut(index) {
            picker.preview = Some(PreviewCache {
                index: item_index,
                generation,
                node,
            });
        }
    }

    /// Refresh the previews of the nodes-mode pickers whose preview node
    /// the last frame painted. A native box refreshes its own preview while
    /// it draws it; a nodes picker's preview is visible only through its
    /// node, so the frame asks for it first.
    pub(super) fn refresh_node_previews(&mut self) {
        let due: Vec<usize> = self
            .lua_ui
            .overlays
            .iter()
            .enumerate()
            .filter(|(_, picker)| {
                picker.spec.render == PickerRender::Nodes
                    && self.lua_ui.picker_previews.contains(&picker.spec.id)
            })
            .map(|(index, _)| index)
            .collect();
        for index in due {
            self.refresh_preview(index);
        }
    }

    fn draw_toasts(&self, frame: &mut ratatui::Frame, area: Rect, styles: &OverlayStyles) {
        use ratatui::text::{Line, Span};
        use ratatui::widgets::Paragraph;
        use unicode_width::UnicodeWidthStr;

        let mut y = area.y;
        for toast in &self.lua_ui.toasts {
            let text: String = toast
                .toast
                .text
                .chars()
                .map(|c| if c.is_control() { ' ' } else { c })
                .collect();
            let style = match toast.toast.level {
                ToastLevel::Info => styles.item,
                ToastLevel::Warn => styles.warn,
                ToastLevel::Error => styles.err,
            };
            let room = (area.width as usize).saturating_sub(4).min(70);
            if room == 0 || y + 3 > area.y + area.height {
                break;
            }
            let shown = crate::text::ellipsize(&text, room);
            let width = (shown.width() + 4) as u16;
            let rect = Rect {
                x: area.x + area.width - width,
                y,
                width,
                height: 3,
            };
            let block = ratatui::widgets::Block::default()
                .borders(ratatui::widgets::Borders::ALL)
                .border_type(ratatui::widgets::BorderType::Rounded)
                .border_style(styles.border);
            let inner = block.inner(rect);
            super::inspection::region("toast", "", rect);
            frame.render_widget(ratatui::widgets::Clear, rect);
            frame.render_widget(block, rect);
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(format!(" {shown} "), style))),
                inner,
            );
            y += 3;
        }
    }

    // ---- events ----------------------------------------------------------

    /// Run the handlers of `event`, with the context `ctx` builds. The
    /// context is built only when a handler listens.
    pub(super) fn fire_ui_event(&mut self, event: &str, ctx: impl FnOnce() -> Json) {
        if !self.lua.wants_event(event) {
            return;
        }
        self.before_lua();
        let errors = self.lua.fire_event(event, ctx(), None);
        self.report_handler_errors(errors);
    }

    /// Hand a server event to the handlers that listed its name. The event
    /// is serialized only when one did.
    /// The reply to a request that stood a `claim_error` ends the claim.
    /// True when one did: the reply is the caller's, and the transcript
    /// does not show it.
    pub(super) fn claimed_reply(&mut self, event: &ServerEvent) -> bool {
        let name = match event {
            ServerEvent::SessionList { .. } => "ListSessions",
            ServerEvent::TurnList { .. } => "ListTurns",
            ServerEvent::SessionSearchResults { .. } => "SearchSessions",
            ServerEvent::SessionDeleted { .. } => "DeleteSession",
            ServerEvent::SessionExported { .. } => "ExportSession",
            _ => return false,
        };
        let claims = std::mem::take(&mut self.lua_ui.error_claims);
        let mut taken = false;
        for claim in claims {
            if claim.name == name && !taken {
                self.lua.drop_callback(&claim.callback);
                taken = true;
            } else {
                self.lua_ui.error_claims.push_back(claim);
            }
        }
        taken
    }

    /// Give an `Error` event to the oldest claim standing. True when one took
    /// it, so the transcript does not show it.
    pub(super) fn claimed_error(&mut self, message: &str) -> bool {
        let Some(claim) = self.lua_ui.error_claims.pop_front() else {
            return false;
        };
        self.before_lua();
        if let Err(e) = self.lua.call_error_claim(&claim.callback, message) {
            self.report_callback_error("host", "rb.ui.ipc.send", &e.to_string());
        }
        true
    }

    pub(super) fn fire_server_event(&mut self, event: &ServerEvent) {
        if !self.lua.wants_event("server.event") {
            return;
        }
        let Some(variant) = crate::lua::variant_name(event) else {
            return;
        };
        if !self.lua.wants_server_event(variant) {
            return;
        }
        let Ok(json) = serde_json::to_value(event) else {
            return;
        };
        // An enum serializes as its variant's name, or as an object holding
        // the one variant.
        let payload = match json {
            Json::String(_) => json!({}),
            Json::Object(map) if map.len() == 1 => map.into_iter().next().expect("one entry").1,
            _ => return,
        };
        self.before_lua();
        let ctx = json!({ "type": variant, "payload": payload });
        let errors = self.lua.fire_event("server.event", ctx, Some(variant));
        self.report_handler_errors(errors);
    }

    /// Fire `colorscheme` when the active theme changed since the last look,
    /// with the theme that is in use now, and say the link cycles
    /// resolutions have met, each once.
    pub(super) fn observe_theme(&mut self) {
        let (now, reports) = {
            let themes = self.lua.registries.themes.lock().unwrap();
            (
                themes.active_id().unwrap_or_default().to_string(),
                themes.take_reports(),
            )
        };
        if self.lua_ui.seen.theme.is_empty() {
            self.lua_ui.seen.theme = now;
        } else if self.lua_ui.seen.theme != now {
            let from = std::mem::replace(&mut self.lua_ui.seen.theme, now.clone());
            self.fire_ui_event("colorscheme", || json!({ "from": from, "theme": now }));
        }
        for text in reports {
            self.host_notice(HostNotice::callback_error(text, "theme".into()));
        }
    }

    /// Fire what the runtime can only learn by looking at its own state: the
    /// UI mode changed, a turn began or ended.
    pub(super) fn observe_lua_events(&mut self) {
        self.observe_theme();
        // This runs at every pass of the loop, so it compares before it
        // copies.
        if self.lua_ui.seen.mode.is_empty() {
            self.lua_ui.seen.mode.clone_from(&self.surface.mode);
        } else if self.lua_ui.seen.mode != self.surface.mode {
            let mode = self.surface.mode.clone();
            let from = std::mem::replace(&mut self.lua_ui.seen.mode, mode.clone());
            self.fire_ui_event("mode.changed", || json!({ "from": from, "to": mode }));
        }

        let running = self.is_agent_running();
        if running == self.lua_ui.seen.turn_running {
            return;
        }
        self.lua_ui.seen.turn_running = running;
        let session = self.snapshot.session_id.clone();
        if running {
            self.lua_ui.seen.turn_started = Some(Instant::now());
            self.lua_ui.seen.stop_reason = None;
            self.fire_ui_event("turn.started", || json!({ "session_id": session }));
        } else {
            let millis = self
                .lua_ui
                .seen
                .turn_started
                .take()
                .map_or(0, |at| at.elapsed().as_millis() as u64);
            let stop = self.lua_ui.seen.stop_reason.take().unwrap_or("end_turn");
            self.fire_ui_event(
                "turn.finished",
                || json!({ "session_id": session, "stop_reason": stop, "duration_ms": millis }),
            );
        }
    }

    /// Note how the turn that runs ends, from the event that says so.
    pub(super) fn note_turn_ending(&mut self, event: &ServerEvent) {
        let reason = match event {
            ServerEvent::TurnCancelled { .. } => "cancelled",
            ServerEvent::TurnLimitReached { .. } => "max_turns",
            ServerEvent::Error { .. } => "error",
            _ => return,
        };
        self.lua_ui.seen.stop_reason = Some(reason);
    }

    /// What a server event is also, when a handler listens: taken before the
    /// view takes the event in, since that consumes it.
    pub(super) fn what_the_event_also_is(&self, event: &ServerEvent) -> Option<AlsoIs> {
        let wants = |name: &str| self.lua.wants_event(name);
        match event {
            ServerEvent::MessageAdded { message } if wants("message.added") => {
                Some(AlsoIs::Message(message.clone()))
            }
            ServerEvent::SessionOpened { session_id, .. } if wants("session.opened") => {
                Some(AlsoIs::Opened {
                    session_id: session_id.clone(),
                    attached: false,
                })
            }
            ServerEvent::AttachAccepted { session_id, .. } if wants("session.opened") => {
                Some(AlsoIs::Opened {
                    session_id: session_id.clone(),
                    attached: true,
                })
            }
            ServerEvent::BatchApprovalRequested { .. } if wants("approval.requested") => {
                Some(AlsoIs::Approval)
            }
            // A daemon notice is always also a host notice: a claimed msg
            // layer hears it, and the native toast is the fallback.
            ServerEvent::Info { message } => Some(AlsoIs::Notice {
                text: message.clone(),
                level: "info",
            }),
            ServerEvent::Error { message, .. } => Some(AlsoIs::Notice {
                text: message.clone(),
                level: "error",
            }),
            ServerEvent::Plugin {
                plugin,
                name,
                payload,
                ..
            } if wants("plugin.event") => Some(AlsoIs::Plugin {
                plugin: plugin.clone(),
                name: name.clone(),
                payload: payload.clone(),
            }),
            _ => None,
        }
    }

    /// The events a server event is also: `message.added`, `session.opened`,
    /// `approval.requested`, `notice`, `plugin.event`. Called after the view took the event
    /// in.
    pub(super) fn fire_what_the_event_also_is(&mut self, also: AlsoIs) {
        match also {
            AlsoIs::Message(message) => {
                let index = self.snapshot.transcript.messages.len().saturating_sub(1);
                self.fire_ui_event(
                    "message.added",
                    || json!({ "index": index, "message": message }),
                );
            }
            AlsoIs::Opened {
                session_id,
                attached,
            } => {
                self.fire_ui_event(
                    "session.opened",
                    || json!({ "session_id": session_id, "attached": attached }),
                );
            }
            AlsoIs::Approval => {
                let items: Vec<Json> = self
                    .snapshot
                    .approval
                    .batch
                    .iter()
                    .map(|item| {
                        json!({
                            "approval_id": item.approval_id,
                            "tool": item.tool_name,
                            "input": item.args,
                            "reason": item.reason,
                            "mode": item.mode,
                            "matched_rules": item.matched_rules,
                            "grants": item.grants,
                        })
                    })
                    .collect();
                self.fire_ui_event("approval.requested", || json!({ "items": items }));
            }
            AlsoIs::Notice { text, level } => {
                self.fire_ui_event(
                    "notice",
                    || json!({ "text": text, "level": level, "source": "daemon" }),
                );
                let notice_level = if level == "error" {
                    ToastLevel::Error
                } else {
                    ToastLevel::Info
                };
                self.host_notice(HostNotice::daemon(text, notice_level));
            }
            AlsoIs::Plugin {
                plugin,
                name,
                payload,
            } => {
                self.fire_ui_event(
                    "plugin.event",
                    || json!({ "plugin": plugin, "name": name, "payload": payload }),
                );
            }
        }
    }

    /// The terminal window gained or lost focus, and the daemon is asked to
    /// read the session's repository again when it gained it: a `git checkout`
    /// made in another terminal is most likely to have happened by then.
    pub(super) async fn terminal_focus(&mut self, focused: bool) {
        let gained = focused && !self.lua_ui.focused;
        self.terminal_focus_changed(focused);
        if !gained {
            return;
        }
        let Some(session_id) = self.snapshot.session_id.clone() else {
            return;
        };
        if let Err(error) = self
            .client
            .send(ClientRequest::RefreshGitStatus { session_id })
            .await
        {
            tracing::debug!(%error, "the git status refresh was not sent");
        }
    }

    /// The terminal window gained or lost focus.
    pub(super) fn terminal_focus_changed(&mut self, focused: bool) {
        if self.lua_ui.focused == focused {
            return;
        }
        self.lua_ui.focused = focused;
        if focused {
            self.check_config_stale();
        }
        self.fire_ui_event("focus", || json!({ "focused": focused }));
    }

    /// Keep checking for project edits while the client already needs a
    /// restart. Project bytes come from the daemon, so they need a reload first.
    pub(super) fn check_config_stale(&mut self) -> bool {
        if self.lua_ui.config_hint == Some(PROJECT_NOTICE) {
            return false;
        }
        let now = std::time::SystemTime::now();
        if self.lua_ui.stamp.project_changed(now) {
            self.show_config_hint(PROJECT_NOTICE);
        } else if self.lua_ui.config_hint.is_none() && self.lua_ui.stamp.local_changed(now) {
            self.show_config_hint(STALE_UI_NOTICE);
        } else {
            return false;
        }
        true
    }

    pub(super) fn config_reloaded(&mut self) {
        self.check_config_stale();
        if self.lua_ui.config_hint == Some(PROJECT_NOTICE) {
            self.lua_ui.stamp.project_reloaded();
            self.show_config_hint(STALE_UI_NOTICE);
        }
    }

    fn show_config_hint(&mut self, message: &'static str) {
        self.lua_ui.config_hint = Some(message);
        self.diagnostics.clear_kind(UiDiagnosticKind::ConfigStale);
        self.diagnostics.push(UiDiagnostic {
            kind: UiDiagnosticKind::ConfigStale,
            severity: UiDiagnosticSeverity::Info,
            message: message.into(),
            source: None,
            registry_id: None,
        });
    }

    /// The terminal changed size.
    pub(super) fn terminal_resized(&mut self, width: u16, height: u16) {
        self.surface.transcript_mouse_area = None;
        self.fire_ui_event("resize", || json!({ "width": width, "height": height }));
    }

    /// Tell the handlers `ui.ready`, once for each VM, when the loop runs.
    pub(super) fn announce_ui_ready(&mut self) {
        if !self.lua_ui.running || self.lua_ui.ready_announced {
            return;
        }
        self.lua_ui.ready_announced = true;
        self.fire_ui_event("ui.ready", || json!({}));
    }

    /// The loop starts: the handlers hear `ui.ready`, and what loading the
    /// UI's files found is shown at last.
    pub(super) fn begin_lua_ui(&mut self) {
        self.lua_ui.running = true;
        self.announce_ui_ready();
        for notice in std::mem::take(&mut self.lua_ui.startup_notices) {
            self.host_notice(notice);
        }
    }

    /// Swap in a rebuilt UI VM, for a session that wants other plugins. Its request ids go on from the old one's: the daemon's
    /// reply to a request the old VM made must not reach a request of the
    /// new one.
    pub(super) fn replace_lua_host(&mut self, host: UiLuaHost) {
        host.number_requests_after(&self.lua);
        self.lua = host;
        self.lua_host_replaced();
    }

    /// The UI VM was built again. Its handlers are new, and what pointed
    /// into the old VM is gone.
    pub(super) fn lua_host_replaced(&mut self) {
        self.surface.transcript_mouse_area = None;
        self.lua_ui.host_replaced();
        self.announce_ui_ready();
    }
}

/// What the user is told when the files the UI was built from change.
pub(crate) const STALE_UI_NOTICE: &str = "/restart — config updated";
const PROJECT_NOTICE: &str = "/reload then /restart — project config updated";
