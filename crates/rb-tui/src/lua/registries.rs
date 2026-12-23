//! The registries a UI Lua host fills, and the values its callbacks return.

use super::*;
use std::time::Duration;

/// The callback ids `rb.ui.keymap.set` keeps for function actions, one per
/// owner and slot. The binding names the id, so `unset` and a re-set on the
/// slot take the callback out with the claim and a rebinding panel leaks no
/// registry refs. The number of function bindings is the number of keys the
/// UI's panels bind, so a scan stays short.
#[derive(Default)]
pub struct KeymapFnSlots(Vec<(ClaimOwner, KeyBindingKey, String)>);

impl KeymapFnSlots {
    /// The id of `owner`'s function binding on `key`, taken out of the table.
    pub fn take(&mut self, owner: &ClaimOwner, key: &KeyBindingKey) -> Option<String> {
        let at = self.0.iter().position(|(o, k, _)| o == owner && k == key)?;
        Some(self.0.remove(at).2)
    }

    /// Keep `id` as `owner`'s function binding on `key`, replacing the one
    /// the slot held.
    pub fn put(&mut self, owner: ClaimOwner, key: KeyBindingKey, id: String) {
        self.0.retain(|(o, k, _)| !(o == &owner && k == &key));
        self.0.push((owner, key, id));
    }

    /// Every slot holding a function binding, for a sweep after `clear`.
    pub fn slots(&self) -> Vec<(ClaimOwner, KeyBindingKey)> {
        self.0
            .iter()
            .map(|(o, k, _)| (o.clone(), k.clone()))
            .collect()
    }
}

#[derive(Clone, Debug, Default)]
pub struct StatuslineSpec {
    pub left: Vec<String>,
    pub center: Vec<String>,
    pub right: Vec<String>,
    pub separator: String,
}

#[derive(Clone, Debug)]
pub struct StatuslineSegmentSpec {
    pub label: String,
    pub callback_id: String,
}

/// The three groups of a composition.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum StatuslineGroup {
    Left,
    Center,
    Right,
}

impl StatuslineGroup {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Left => "left",
            Self::Center => "center",
            Self::Right => "right",
        }
    }
}

impl std::str::FromStr for StatuslineGroup {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "left" => Ok(Self::Left),
            "center" => Ok(Self::Center),
            "right" => Ok(Self::Right),
            other => Err(format!(
                "unknown group {other:?} (expected left, center or right)"
            )),
        }
    }
}

impl StatuslineSpec {
    fn group_mut(&mut self, group: StatuslineGroup) -> &mut Vec<String> {
        match group {
            StatuslineGroup::Left => &mut self.left,
            StatuslineGroup::Center => &mut self.center,
            StatuslineGroup::Right => &mut self.right,
        }
    }

    pub fn group(&self, group: StatuslineGroup) -> &[String] {
        match group {
            StatuslineGroup::Left => &self.left,
            StatuslineGroup::Center => &self.center,
            StatuslineGroup::Right => &self.right,
        }
    }
}

/// A segment a plugin put into a composition with `rb.ui.statusline.insert`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatuslineInsert {
    pub composition: String,
    pub group: StatuslineGroup,
    pub segment: String,
    pub after: Option<String>,
    pub before: Option<String>,
    /// Who inserted it, as `Owner::key` reads.
    pub owner: String,
    /// The segment `after` or `before` named was not in the group, so this one
    /// went to the end of it.
    pub anchor_missing: bool,
}

/// What stops an insert from showing, or from showing where it asked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StatuslineProblemKind {
    /// A later `patch` or the owner's own list took the segment out of its
    /// group.
    Dropped,
    /// No `rb.ui.statusline.segment` of that name exists, so nothing draws.
    UnknownSegment,
    /// The segment it asked to follow or precede was not there.
    AnchorMissing,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatuslineProblem {
    pub composition: String,
    pub group: StatuslineGroup,
    pub segment: String,
    pub owner: String,
    pub kind: StatuslineProblemKind,
}

impl StatuslineProblem {
    /// The finding as a sentence, for the UI tab of `/health`.
    pub fn message(&self) -> String {
        let what = format!(
            "statusline.insert of segment '{}' into the {} group of '{}'",
            self.segment,
            self.group.as_str(),
            self.composition
        );
        match self.kind {
            StatuslineProblemKind::Dropped => format!(
                "{what} has no effect: the group was replaced after the insert and no longer lists it"
            ),
            StatuslineProblemKind::UnknownSegment => format!(
                "{what} shows nothing: no segment named '{}' is registered",
                self.segment
            ),
            StatuslineProblemKind::AnchorMissing => format!(
                "{what} went to the end of the group: the segment it named for its place is not there"
            ),
        }
    }

    /// Whether the segment can never show, as opposed to showing in another
    /// place than asked.
    pub fn is_fatal(&self) -> bool {
        self.kind != StatuslineProblemKind::AnchorMissing
    }
}

/// The msg layer's claim on the host's notices (`rb.ui.msg_claim`): the
/// callback that stands in for the native toast while it holds the claim.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MsgClaim {
    /// The callback id in [`UiRegistries::callbacks`].
    pub callback: String,
    /// Who claimed, as `rb.ui.msg_claim` delivered it.
    pub owner: String,
}

/// The one claim the host's notices go to, and the ids handed out for one.
#[derive(Default)]
pub struct MsgClaimSlot {
    next: u64,
    claim: Option<MsgClaim>,
}

impl MsgClaimSlot {
    /// The claim that stands, if any.
    pub fn claim(&self) -> Option<MsgClaim> {
        self.claim.clone()
    }

    /// A fresh callback id, so a handle of a replaced claim is not that
    /// claim's to take down.
    pub fn next_callback(&mut self) -> String {
        self.next += 1;
        format!("msg.claim.{}", self.next)
    }

    /// Stand `claim` in place of whatever stood.
    pub fn set(&mut self, claim: MsgClaim) {
        self.claim = Some(claim);
    }

    /// Take the claim down when it is the one `callback` named.
    pub fn release(&mut self, callback: &str) {
        if self
            .claim
            .as_ref()
            .is_some_and(|claim| claim.callback == callback)
        {
            self.claim = None;
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct StatuslineRegistry {
    pub compositions: BTreeMap<String, StatuslineSpec>,
    pub segments: BTreeMap<String, StatuslineSegmentSpec>,
    inserts: Vec<StatuslineInsert>,
}

impl StatuslineRegistry {
    /// Install a composition under `id`. The caller has claimed the id, so a
    /// composition already there is the one this replaces.
    pub fn register_composition(&mut self, id: String, spec: StatuslineSpec) {
        self.compositions.insert(id, spec);
    }

    pub fn patch_composition(
        &mut self,
        id: &str,
        patch: StatuslineSpec,
        present: [bool; 4],
    ) -> Result<()> {
        let existing = self
            .compositions
            .get_mut(id)
            .ok_or_else(|| anyhow!("statusline '{}' not found", id))?;
        if present[0] {
            existing.left = patch.left;
        }
        if present[1] {
            existing.center = patch.center;
        }
        if present[2] {
            existing.right = patch.right;
        }
        if present[3] {
            existing.separator = patch.separator;
        }
        Ok(())
    }

    /// Put a segment into a group of a composition, after or before another
    /// segment of the group, or at its end. A segment the group already lists
    /// moves. The insert is remembered, so [`problems`](Self::problems) can
    /// say when a later change to the composition took it away.
    pub fn insert(&mut self, mut insert: StatuslineInsert) -> Result<()> {
        if insert.after.is_some() && insert.before.is_some() {
            return Err(anyhow!("`after` and `before` cannot both be set"));
        }
        let spec = self
            .compositions
            .get_mut(&insert.composition)
            .ok_or_else(|| anyhow!("statusline '{}' not found", insert.composition))?;
        let list = spec.group_mut(insert.group);
        list.retain(|name| *name != insert.segment);
        let place = match (&insert.after, &insert.before) {
            (Some(anchor), _) => list.iter().position(|n| n == anchor).map(|i| i + 1),
            (_, Some(anchor)) => list.iter().position(|n| n == anchor),
            _ => Some(list.len()),
        };
        insert.anchor_missing = place.is_none();
        list.insert(place.unwrap_or(list.len()), insert.segment.clone());
        self.inserts.retain(|known| {
            (&known.composition, known.group, &known.segment)
                != (&insert.composition, insert.group, &insert.segment)
        });
        self.inserts.push(insert);
        Ok(())
    }

    /// The inserts that do not show, or do not show where they asked.
    pub fn problems(&self) -> Vec<StatuslineProblem> {
        let mut out = Vec::new();
        for insert in &self.inserts {
            // Compositions are never removed, so the one an insert named is there.
            let Some(spec) = self.compositions.get(&insert.composition) else {
                continue;
            };
            let kind = if !spec.group(insert.group).contains(&insert.segment) {
                Some(StatuslineProblemKind::Dropped)
            } else if !self.segments.contains_key(&insert.segment) {
                Some(StatuslineProblemKind::UnknownSegment)
            } else if insert.anchor_missing {
                Some(StatuslineProblemKind::AnchorMissing)
            } else {
                None
            };
            if let Some(kind) = kind {
                out.push(StatuslineProblem {
                    composition: insert.composition.clone(),
                    group: insert.group,
                    segment: insert.segment.clone(),
                    owner: insert.owner.clone(),
                    kind,
                });
            }
        }
        out
    }

    pub fn register_segment(&mut self, id: String, spec: StatuslineSegmentSpec) {
        self.segments.insert(id, spec);
    }

    pub fn get_composition(&self, id: &str) -> Option<&StatuslineSpec> {
        self.compositions.get(id)
    }

    pub fn get_segment(&self, id: &str) -> Option<&StatuslineSegmentSpec> {
        self.segments.get(id)
    }
}

/// The context `rb.ui.pickers.open` fills an `opts` table from: the session
/// on screen and its working directory, and each built-in picker's own
/// fields. Every long part — the model list and the provider list — is shared behind an `Arc` and rebuilt only when what it was
/// built from changed, so a keystroke that changes nothing copies none of
/// them. The input line is not published at all.
#[derive(Default)]
pub struct PickerContext {
    pub session_id: Option<String>,
    pub working_dir: Option<String>,
    /// The fields of the picker the part belongs to: `model` holds `models`,
    /// `current` and `context_window`; `provider` holds `providers` and
    /// `current`; `session` holds `current_session_id`.
    pub model: Arc<serde_json::Value>,
    pub provider: Arc<serde_json::Value>,
    pub session: Arc<serde_json::Value>,
}

impl PickerContext {
    /// The part picker `id` reads, when `id` is a built-in with one.
    pub fn own(&self, id: &str) -> Option<&serde_json::Value> {
        Some(match id {
            "model" => &self.model,
            "provider" => &self.provider,
            "session" => &self.session,
            _ => return None,
        })
    }
}

#[derive(Clone, Default)]
pub struct UiRegistries {
    pub actions: Arc<Mutex<ActionRegistry>>,
    pub keymaps: Arc<Mutex<KeymapRegistry>>,
    /// The function bindings of the keymap: which slot each callback id
    /// `rb.ui.keymap.set` made belongs to, so a release finds it.
    pub(super) keymap_fns: Arc<Mutex<KeymapFnSlots>>,
    /// Where each plugin the loader runs was found, so a claim made by
    /// `plugin:<name>` ranks by its root.
    pub plugin_roots: Arc<Mutex<crate::claims::PluginRoots>>,
    /// Calls the user's and the project's files made that wait for the
    /// plugins to register what they name.
    pub(super) deferred: Arc<super::defer::Deferred>,
    /// Set once the loader has frozen the registries. From then on a layout
    /// call is an explicit act of the running UI, not a claim to settle by
    /// rank, so it takes effect whoever made it.
    pub(super) loaded: Arc<std::sync::atomic::AtomicBool>,
    /// Who holds each command, action, panel, theme, segment and completion
    /// source name. The registries keep the holder's spec only.
    pub claims: Arc<Mutex<crate::claims::SlotClaims>>,
    pub commands: Arc<Mutex<CommandRegistry>>,
    pub layouts: Arc<Mutex<LayoutRegistry>>,
    pub panels: Arc<Mutex<PanelRegistry>>,
    pub renderers: Arc<Mutex<RendererRegistry>>,
    pub themes: Arc<Mutex<ThemeRegistry>>,
    pub statusline: Arc<Mutex<StatuslineRegistry>>,
    pub callbacks: Arc<Mutex<CallbackTable>>,
    pub diagnostics: Arc<Mutex<UiDiagnostics>>,
    pub panel_state: Arc<Mutex<BTreeMap<String, serde_json::Value>>>,
    /// The `item_map` lists panels publish, kept apart from `panel_state`
    /// because the value is reset on every render and the list is not.
    /// Lock `panel_state` first when holding both.
    pub item_maps: Arc<Mutex<BTreeMap<String, super::item_map::ItemMapSlot>>>,
    /// Native dictation config + runtime overrides. Backs `rb.dictation.*` and
    /// is read by the TUI runtime when starting a recording. Mirrors the other
    /// registries: Arc-shared so the Lua `rb.dictation.setup` closure and the
    /// runtime reach the same state.
    pub dictation: Arc<Mutex<crate::dictation::DictationRegistry>>,
    /// Options the runtime applies to the terminal. Lua sets them (from
    /// `init.lua` or a command); the runtime reconciles the terminal with them
    /// before each frame.
    pub options: Arc<Mutex<UiOptions>>,
    /// The wrap of the input buffer. `rb.ui.input.layout` draws from it and
    /// the runtime moves the cursor over it, so neither wraps a buffer the
    /// other already has.
    pub input_wrap: Arc<Mutex<crate::input_layout::WrapCache>>,
    /// The label each tool shows under, by tool name. `ui` fills it;
    /// `rb.ui.tool_label(name)` reads it.
    pub tool_labels: Arc<Mutex<BTreeMap<String, String>>>,
    /// What Lua asked the runtime to do (`rb.ui.input.set`, `rb.ui.notify`,
    /// `rb.ui.picker.open`, ...). The runtime takes it up before its next Lua
    /// call and before each frame.
    pub effects: Arc<EffectQueue>,
    /// The input buffer as Lua reads it (`rb.ui.input.get`). The runtime
    /// refreshes it before it calls Lua.
    pub input: Arc<Mutex<InputMirror>>,
    /// The `rb.ui.win` windows as Lua last set them, and the last frame's
    /// geometry (`rb.ui.win.info`, `rb.ui.screen`, `rb.ui.cursor_pos`).
    pub windows: Arc<Mutex<WinTable>>,
    /// The state of every `input` node field and the history rings
    /// (`rb.ui.field`). The runtime edits it on keys, the painter reads it.
    pub inputs: Arc<Mutex<crate::runtime::win_input::InputStore>>,
    /// The offsets of every `scroll` node region (`rb.ui.win.scroll`). The
    /// mouse wheel edits them, the painter reads them.
    pub scrolls: Arc<Mutex<crate::runtime::scroll::ScrollStore>>,
    /// `rb.ui.defer` timers waiting for the loop.
    pub timers: Arc<Mutex<TimerTable>>,
    /// The runtime's diagnostics as `rb.ui.diagnostics` reads them, with the
    /// version they were copied at. Refreshed before each call into Lua.
    pub diagnostics_view: Arc<Mutex<(u64, serde_json::Value)>>,
    /// The width the input wraps to, for `rb.ui.input.cursor_row`. The
    /// runtime refreshes it with the input mirror.
    pub input_width: Arc<std::sync::atomic::AtomicUsize>,
    /// The session's child runs, for `rb.ui.agent.list`. The runtime
    /// refreshes it before it calls Lua.
    pub agents: Arc<Mutex<Vec<serde_json::Value>>>,
    /// The session tree and its clients, for `rb.ui.session.tree`. The
    /// runtime refreshes it before it calls Lua.
    pub live: Arc<Mutex<crate::lua::LiveTree>>,
    /// The approval card as `rb.ui.approval.view` returns it. The runtime
    /// refreshes it before it calls Lua, from the same functions the native
    /// card draws with.
    pub approvals: Arc<Mutex<crate::runtime::approval_card::ApprovalVmInputs>>,
    /// Sources of `@` completion entries (`rb.ui.mention.register`).
    pub mentions: Arc<Mutex<MentionSources>>,
    /// Handler failures a binding ran into (the sources
    /// `rb.ui.mention.collect` asks), for the runtime to report on its next
    /// pump: a binding cannot report them itself.
    pub handler_failures: Arc<Mutex<Vec<HandlerError>>>,
    /// Functions that see a message before it is sent (`rb.ui.on_submit`).
    pub submit_hooks: Arc<Mutex<SubmitHooks>>,
    /// How `rb.ui.clipboard.copy` reaches a clipboard.
    pub clipboard: Arc<Mutex<ClipboardCopy>>,
    /// How `rb.ui.open_url` launches the host's URL handler.
    pub url_opener: Arc<Mutex<UrlOpener>>,
    /// Sources of argument candidates (`rb.ui.completion.register`).
    pub completions: Arc<Mutex<CompletionSources>>,
    /// Handlers `rb.ui.on` added.
    pub events: Arc<Mutex<EventHandlers>>,
    /// The msg layer's claim on the host's notices (`rb.ui.msg_claim`).
    pub msg_claim: Arc<Mutex<MsgClaimSlot>>,
    /// The payloads of the session on screen, for `rb.ui.plugin_state`. The
    /// runtime keeps it as the events come.
    pub plugin_state: Arc<Mutex<PluginState>>,
    /// The waiting questions for `rb.ui.question`: one entry per question,
    /// oldest first, each with the vm `view()` returns. The runtime refreshes
    /// it before it calls Lua.
    pub questions: Arc<Mutex<crate::runtime::QuestionTable>>,
    /// The requests of `rb.ui.request`: queued to send, and waiting for a
    /// reply.
    pub requests: Arc<Mutex<PluginRequests>>,
    /// The context `rb.ui.pickers.open` fills an `opts` table from
    /// ([`PickerContext`]): the session on screen, and each built-in
    /// picker's own fields under its id. The runtime refreshes it before it
    /// calls Lua; a key the caller passed wins over the filled one.
    pub picker_ctx: Arc<Mutex<PickerContext>>,
    /// The directory the user's config was loaded from, set once when the
    /// host is built. `rb.ui.config_dir` reads it; empty in a bare host.
    pub config_dir: Arc<std::sync::OnceLock<std::path::PathBuf>>,
    /// The surface registries: definitions, hooks and replacements
    /// (`crate::surface`). One per host, so its parked Lua values belong to
    /// the host's VM.
    pub surfaces: Arc<Mutex<crate::surface::SurfaceRegistry>>,
    /// The wall-clock budgets, shared with the host so `set_budget` and the
    /// surface hook wrapper read one value. The wrapper reads the hook
    /// ceilings of [`UiLuaBudget`] here.
    pub budget: Arc<Mutex<UiLuaBudget>>,
}

impl UiRegistries {
    /// [`claim_slot`](Self::claim_slot), then `install` when the caller holds
    /// the slot. A failing `install` gives the slot back as it was, so a
    /// registration that errors does not leave its claim standing.
    pub(super) fn claimed(
        &self,
        lua: &Lua,
        kind: &'static str,
        id: &str,
        what: &str,
        force: bool,
        install: impl FnOnce() -> mlua::Result<()>,
    ) -> mlua::Result<()> {
        let checkpoint = self.claims.lock().map_err(lock_err)?.checkpoint(kind, id);
        if !self.claim_slot(lua, kind, id, what, force)? {
            return Ok(());
        }
        let outcome = install();
        if outcome.is_err() {
            self.claims
                .lock()
                .map_err(lock_err)?
                .rollback(kind, id, checkpoint);
        }
        outcome
    }

    /// Claim `id` of registry `kind` for the owner of the running call.
    /// Returns whether the caller installs its spec. A taken slot is not an
    /// error: the claimant of the higher rank holds it, and the other is
    /// listed at freeze. `force` is an explicit `replace`.
    pub(super) fn claim_slot(
        &self,
        lua: &Lua,
        kind: &'static str,
        id: &str,
        what: &str,
        force: bool,
    ) -> mlua::Result<bool> {
        let owner = ClaimOwner::of_call(lua, &self.plugin_roots);
        Ok(self
            .claims
            .lock()
            .map_err(lock_err)?
            .claim(kind, id, owner, what, force))
    }

    /// The label of tool `name`: the one a plugin set, or for a tool of an MCP
    /// server `server · tool`, or the name title-cased with its underscores
    /// read as spaces (`job_output` is `Job Output`).
    pub fn tool_label(&self, name: &str) -> String {
        let labels = self.tool_labels.lock().unwrap_or_else(|e| e.into_inner());
        label_of(&labels, name)
    }
}

fn label_of(labels: &BTreeMap<String, String>, name: &str) -> String {
    if name.is_empty() {
        return "Tool".to_string();
    }
    if let Some(rest) = name.strip_prefix("mcp__")
        && let Some((server, tool)) = rest.split_once("__")
        && !server.is_empty()
        && !tool.is_empty()
    {
        return format!("{server} \u{b7} {tool}");
    }
    if let Some(label) = labels.get(name) {
        return label.clone();
    }
    let parts: Vec<String> = name
        .split('_')
        .filter(|part| !part.is_empty())
        .map(|part| {
            let mut chars = part.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().chain(chars).collect(),
                None => String::new(),
            }
        })
        .collect();
    if parts.is_empty() {
        name.to_string()
    } else {
        parts.join(" ")
    }
}

/// `rb.opt.ui.timing` as the runtime uses it: plain durations, copied out of
/// the options when the UI config loads. Every field is clamped into the
/// range [`rb_schema::config_ui`] defines, so a value that did not come through
/// the collector still cannot starve the event loop or switch off the
/// approval quiet gap.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UiTiming {
    /// Smooth bursts of assistant prose at the display boundary.
    pub smooth_streaming: bool,
    /// How long a frame waits when the one before queued another.
    pub redraw_pace: Duration,
    /// Cursor blink half-period. `None` keeps the cursor steady.
    pub cursor_blink: Option<Duration>,
    /// Rest the keyboard needs before an approval or question card takes a key.
    pub approval_quiet: Duration,
    /// Window for the second Ctrl+C that exits.
    pub cancel_double_press: Duration,
}

impl UiTiming {
    pub fn from_options(options: &rb_schema::config_ui::UiTimingOptions) -> Self {
        use rb_schema::config_ui as k;
        let ms = |knob: rb_schema::knob::Knob, value: u32| {
            Duration::from_millis(knob.clamp_u32(value).into())
        };
        Self {
            smooth_streaming: options.smooth_streaming,
            redraw_pace: ms(k::REDRAW_PACE_MS, options.redraw_pace_ms),
            cursor_blink: (options.cursor_blink_ms != 0)
                .then(|| ms(k::CURSOR_BLINK_MS, options.cursor_blink_ms)),
            approval_quiet: ms(k::APPROVAL_QUIET_MS, options.approval_quiet_ms),
            cancel_double_press: ms(k::CANCEL_DOUBLE_PRESS_MS, options.cancel_double_press_ms),
        }
    }
}

impl Default for UiTiming {
    fn default() -> Self {
        Self::from_options(&Default::default())
    }
}

/// The UI's one spinner clock, `rb.opt.ui.spinner` as the runtime uses it:
/// the frames and the interval as plain data, the phase from an anchor fixed
/// when the registries were built. The waiting spinner of the transcript
/// (`state.ui.spinner`), the dictation indicator and the kit's `Spinner` all
/// read the same frame, so nothing keeps a frame list of its own.
///
/// The interval is clamped into the range `runtime/ui/options/spinner.json`
/// declares, so a value that did not come through the collector still cannot
/// turn the clock into a busy loop.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpinnerClock {
    frames: Vec<String>,
    interval_ms: u64,
    /// When frame 0 showed. Only the phase; every reader shares it.
    anchor: std::time::Instant,
}

impl SpinnerClock {
    /// The frame that shows now.
    pub fn frame(&self) -> &str {
        let ms = self.anchor.elapsed().as_millis() as u64;
        let step = self.interval_ms.max(1);
        &self.frames[((ms / step) % self.frames.len() as u64) as usize]
    }

    /// How long one frame lasts.
    pub fn interval(&self) -> Duration {
        Duration::from_millis(self.interval_ms)
    }

    /// The frames, in order.
    pub fn frames(&self) -> &[String] {
        &self.frames
    }

    /// Take the option's frames and interval, keeping the anchor. Frames
    /// that are not a nonempty list of strings and an interval outside its
    /// range leave what was there (a function option value reads as a
    /// marker string, until a surface evaluates it).
    pub fn set_options(&mut self, frames: &[String], interval_ms: u64) {
        if !frames.is_empty() {
            self.frames = frames.to_vec();
        }
        self.interval_ms = interval_ms.clamp(SPINNER_INTERVAL_MS.0, SPINNER_INTERVAL_MS.1);
    }
}

/// The interval bounds of `runtime/ui/options/spinner.json`, mirrored so a
/// value no collector checked still cannot starve the loop.
pub const SPINNER_INTERVAL_MS: (u64, u64) = (16, 1_000);

impl Default for SpinnerClock {
    fn default() -> Self {
        Self {
            frames: vec!["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"]
                .into_iter()
                .map(str::to_string)
                .collect(),
            interval_ms: 100,
            anchor: std::time::Instant::now(),
        }
    }
}

/// `rb.opt.ui.scrollbar` as the runtime uses it: the glyphs every scrollbar
/// draws — the kit's lists, tables and views, the pickers, and the
/// transcript's own (which Rust paints).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScrollbarOptions {
    /// The track's glyph, one column wide.
    pub track: String,
    /// The thumb's glyph.
    pub thumb: String,
    /// The fewest rows the thumb shows, so a long list still has one.
    pub min_thumb: u32,
}

impl Default for ScrollbarOptions {
    fn default() -> Self {
        Self {
            track: "│".into(),
            thumb: "┃".into(),
            min_thumb: 1,
        }
    }
}

/// `rb.opt.ui.transcript.scrollbar`: the transcript's scrollbar, painted by
/// Rust beside the panel's rows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TranscriptScrollbarOptions {
    /// Whether the transcript draws a scrollbar at all. Off by default.
    pub enabled: bool,
    /// `"left"` or `"right"`, the column the bar paints in.
    pub side: String,
    /// How long after the last scroll change the bar stays up. 0 keeps it up
    /// while the transcript overflows.
    pub auto_hide_ms: u64,
}

impl Default for TranscriptScrollbarOptions {
    fn default() -> Self {
        Self {
            enabled: false,
            side: "right".into(),
            auto_hide_ms: 1_500,
        }
    }
}

/// `rb.opt.ui.transcript.jump_hint`: the pill over the transcript's last row
/// while it is scrolled away from the live bottom, painted by Rust.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TranscriptJumpHintOptions {
    /// Whether the pill shows at all. On by default.
    pub enabled: bool,
    /// Its words. `{rows}` is the rows below the viewport and `{key}` the key
    /// bound to `transcript.scroll_bottom` (nothing when none is).
    pub text: String,
}

impl TranscriptJumpHintOptions {
    const TEXT: &'static str = "↓ Jump to bottom  {rows} more rows  {key}";

    pub(crate) fn uses_default_text(&self) -> bool {
        self.text == Self::TEXT
    }
}

impl Default for TranscriptJumpHintOptions {
    fn default() -> Self {
        Self {
            enabled: true,
            text: Self::TEXT.into(),
        }
    }
}

/// `rb.opt.ui.transcript` as the runtime uses it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TranscriptOptions {
    pub thinking_open: bool,
    pub search_collapsed_thinking: bool,
    pub scrollbar: TranscriptScrollbarOptions,
    pub jump_hint: TranscriptJumpHintOptions,
}

/// The column names `rb.opt.ui.autocomplete.columns` knows.
pub const AC_COLUMNS: [&str; 5] = ["icon", "name", "hint", "description", "kind"];

/// `rb.opt.ui.autocomplete`, declared by `runtime/ui/options/autocomplete.json`
/// and folded into the runtime leniently: an option may hold a function —
/// parked in Lua, evaluated through `rb.ui.surface.opt` when the surface
/// draws — and a value of the wrong shape leaves what was there.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AutocompleteOptions {
    pub border: String,
    pub placement: String,
    pub max_rows: u16,
    pub max_width: u16,
    pub name_width: Option<u16>,
    pub selection_marker: String,
    /// One glyph per item kind, drawn in the icon column.
    pub icons: BTreeMap<String, String>,
    pub show_icons: bool,
    pub kind_column: bool,
    /// One label per item kind, drawn in the kind column.
    pub kinds: BTreeMap<String, String>,
    /// The columns the popup draws, in order.
    pub columns: Vec<String>,
}

impl Default for AutocompleteOptions {
    fn default() -> Self {
        Self {
            border: "rounded".into(),
            placement: "above".into(),
            max_rows: 8,
            max_width: u16::MAX,
            name_width: None,
            selection_marker: String::new(),
            icons: [
                ("command", "/"),
                ("skill", "◆"),
                ("mcp", "⚡"),
                ("plugin", "◇"),
                ("file", "·"),
                ("dir", "▸"),
                ("agent", "@"),
                ("arg", "·"),
            ]
            .into_iter()
            .map(|(kind, glyph)| (kind.to_string(), glyph.to_string()))
            .collect(),
            show_icons: true,
            kind_column: true,
            kinds: [
                "command", "skill", "mcp", "plugin", "file", "dir", "agent", "arg",
            ]
            .iter()
            .map(|kind| ((*kind).to_string(), (*kind).to_string()))
            .collect(),
            columns: AC_COLUMNS.iter().map(|c| (*c).to_string()).collect(),
        }
    }
}

impl AutocompleteOptions {
    /// Fold the effective `rb.opt.ui.autocomplete` table over the defaults:
    /// every key is optional, and one of the wrong shape (or a parked
    /// function, which stays for the surface to evaluate) leaves what was
    /// there rather than failing the load.
    pub fn fold(&mut self, value: &serde_json::Value) {
        if let Some(border) = enum_str(value.get("border"), AUTOCOMPLETE_BORDERS) {
            self.border = border.to_string();
        }
        if let Some(placement) = enum_str(value.get("placement"), ["above", "below"]) {
            self.placement = placement.to_string();
        }
        if let Some(rows) = value.get("max_rows").and_then(|v| v.as_u64())
            && (1..=100).contains(&rows)
        {
            self.max_rows = rows as u16;
        }
        if let Some(width) = in_u16(value.get("max_width")) {
            self.max_width = width;
        }
        if let Some(width) = in_u16(value.get("name_width")) {
            self.name_width = Some(width);
        }
        if let Some(marker) = value.get("selection_marker").and_then(|v| v.as_str())
            && !marker.chars().any(char::is_control)
            && marker.chars().count() <= 8
        {
            self.selection_marker = marker.to_string();
        }
        fold_str_map(value.get("icons"), &mut self.icons);
        if let Some(show) = value.get("show_icons").and_then(|v| v.as_bool()) {
            self.show_icons = show;
        }
        if let Some(kind) = value.get("kind_column").and_then(|v| v.as_bool()) {
            self.kind_column = kind;
        }
        fold_str_map(value.get("kinds"), &mut self.kinds);
        if let Some(columns) = value.get("columns").and_then(|v| v.as_array()) {
            let known: Vec<String> = columns
                .iter()
                .filter_map(|column| column.as_str())
                .filter(|column| AC_COLUMNS.contains(column))
                .map(str::to_string)
                .collect();
            if !known.is_empty() {
                self.columns = known;
            }
        }
    }

    /// The icon an item of `kind` draws, or none when the kind has no glyph.
    pub fn icon(&self, kind: &str) -> &str {
        self.icons.get(kind).map(String::as_str).unwrap_or("")
    }

    /// The label an item of `kind` draws in the kind column.
    pub fn kind_label<'a>(&'a self, kind: &'a str) -> &'a str {
        self.kinds.get(kind).map(String::as_str).unwrap_or(kind)
    }

    /// The columns the popup draws, in the configured order: `columns`
    /// filtered by `show_icons` and `kind_column`. Only these lay out; a
    /// column a row names that is not here draws nothing.
    pub fn active_columns(&self) -> Vec<&str> {
        self.columns
            .iter()
            .map(String::as_str)
            .filter(|column| match *column {
                "icon" => self.show_icons,
                "kind" => self.kind_column,
                _ => true,
            })
            .collect()
    }
}

const AUTOCOMPLETE_BORDERS: [&str; 5] = ["rounded", "plain", "double", "thick", "none"];

fn enum_str<'a>(
    value: Option<&'a serde_json::Value>,
    values: impl IntoIterator<Item = &'a str>,
) -> Option<&'a str> {
    let text = value?.as_str()?;
    values
        .into_iter()
        .any(|known| known == text)
        .then_some(text)
}

fn in_u16(value: Option<&serde_json::Value>) -> Option<u16> {
    value
        .and_then(|v| v.as_u64())
        .filter(|v| (1..=u16::MAX as u64).contains(v))
        .map(|v| v as u16)
}

fn fold_str_map(value: Option<&serde_json::Value>, into: &mut BTreeMap<String, String>) {
    if let Some(map) = value.and_then(|v| v.as_object()) {
        for (key, val) in map {
            if let Some(val) = val.as_str() {
                into.insert(key.clone(), val.to_string());
            }
        }
    }
}

/// `rb.opt.ui.picker` as the runtime paints it: the chrome of the lists it
/// draws. The four built-in pickers (`model`, `provider`, `session`,
/// `file`) are named by their id.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PickerOptions {
    /// The query line's prefix, when a presentation names no other.
    pub prompt: String,
    /// A prefix of one picker's query line by id, over `prompt`.
    pub prompts: std::collections::BTreeMap<String, String>,
    /// Whether the shared list draws a scrollbar. On by default.
    pub scrollbar: bool,
    /// The column names of a columned row, by picker id: a column with no
    /// style of its own draws in `ui.picker.col.<name>` when the theme
    /// defines the group (the name by position).
    pub columns: std::collections::BTreeMap<String, Vec<String>>,
}

impl Default for PickerOptions {
    fn default() -> Self {
        Self {
            prompt: "\u{203a} ".into(),
            prompts: std::collections::BTreeMap::new(),
            scrollbar: true,
            columns: std::collections::BTreeMap::from([
                (
                    "model".into(),
                    vec![
                        "model".into(),
                        "provider".into(),
                        "context".into(),
                        "cost".into(),
                    ],
                ),
                (
                    "provider".into(),
                    vec!["name".into(), "auth".into(), "models".into()],
                ),
                (
                    "session".into(),
                    vec![
                        "title".into(),
                        "updated".into(),
                        "messages".into(),
                        "cwd".into(),
                    ],
                ),
            ]),
        }
    }
}

/// Terminal-level options, set through `rb.ui.*` and applied by the runtime.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UiOptions {
    /// Capture mouse events, so the wheel scrolls the transcript. Off hands
    /// the mouse back to the terminal, which then selects text without Shift.
    /// Backs `rb.ui.mouse.*`.
    pub mouse: bool,
    pub autocomplete: AutocompleteOptions,
    /// The `rb.opt.ui.input` mirror the runtime folds from the surface
    /// options: geometry keys, the state entries that touch them, and the
    /// terminal cursor.
    pub input: crate::input_layout::InputOptions,
    /// Redraw pace, blink, approval quiet gap and Ctrl+C window.
    pub timing: UiTiming,
    /// The one spinner clock: frames, interval, phase. Backs
    /// `state.ui.spinner` and `rb.ui.spinner()`.
    pub spinner: SpinnerClock,
    /// The glyphs every scrollbar draws, kit and transcript alike.
    pub scrollbar: ScrollbarOptions,
    /// The transcript's own scrollbar, painted by Rust. Default off.
    pub transcript: TranscriptOptions,
    /// The chrome every picker shares, painted by Rust.
    pub picker: PickerOptions,
    /// The popup that lists the keys that can follow a started chord.
    pub key_hints: rb_schema::config_ui::KeyHintsOptions,
    /// Panels that start hidden: `rb.opt.ui.panels.default_hidden`.
    pub hidden_panels: Vec<String>,
}

impl Default for UiOptions {
    fn default() -> Self {
        Self {
            mouse: true,
            autocomplete: Default::default(),
            input: Default::default(),
            timing: UiTiming::default(),
            spinner: SpinnerClock::default(),
            scrollbar: ScrollbarOptions::default(),
            transcript: TranscriptOptions::default(),
            picker: PickerOptions::default(),
            key_hints: Default::default(),
            hidden_panels: Vec::new(),
        }
    }
}

/// Timing splits for one panel-render call, in microseconds. Populated by the
/// panel-render entry points so the draw loop can attribute per-frame overhead
/// without re-timing work that happens inside the Lua host.
///
/// - `ctx_us`: convert the per-panel `ctx` JSON to a Lua value and attach the
///   shared `state`/`diagnostics` tables.
/// - `lua_us`: the user Lua render function call itself.
/// - `node_us`: convert the returned Lua value to a `RenderNode` and validate it.
#[derive(Debug, Default, Clone, Copy)]
pub struct PanelRenderSplits {
    pub ctx_us: u64,
    pub lua_us: u64,
    pub node_us: u64,
}

#[derive(Debug, Default)]
pub struct SegmentRender {
    pub text: String,
    pub style: Option<String>,
    pub icon: Option<String>,
    pub min_width: Option<u16>,
    /// Differently styled parts of one segment. When present they replace
    /// `text` and `style` on screen; `icon` and `min_width` do not apply.
    pub spans: Vec<(String, Option<String>)>,
    /// Smaller forms of the segment, each smaller than the one before. A line
    /// too narrow for the segment tries them in order before it drops the
    /// segment (`statusline_layout::compose`). A form carries no forms.
    pub forms: Vec<SegmentRender>,
    /// Ids of segments the line drops before this one, though they stand
    /// before it in its group (`statusline_layout::compose`).
    pub outlasts: Vec<String>,
}

#[derive(Debug)]
pub enum CommandResult {
    Ipc(serde_json::Value),
    UiAction(String),
    Modal(serde_json::Value),
    /// Text for the transcript, as a system message: the answer of a
    /// command that has nothing to ask the daemon.
    Notice(String),
    /// A structured answer, a `ContentBlock::CommandNotice`, which the
    /// transcript's renderer draws.
    Report(rb_schema::transcript::ContentBlock),
    None,
}

impl CommandResult {
    /// A structured answer that names no command gets the line the user
    /// typed, for its echo.
    pub fn echoed(mut self, input: &str) -> Self {
        if let CommandResult::Report(rb_schema::transcript::ContentBlock::CommandNotice {
            command,
            ..
        }) = &mut self
            && command.is_none()
        {
            *command = Some(input.to_string());
        }
        self
    }
}
