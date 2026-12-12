//! The `rb.ui.win` host on the runtime (design 5.2.1, 5.2.4): the windows
//! open, their place on the focus stack, the keys they take, their render
//! cache, and the frame that draws them.
//!
//! The spec is Lua's, through effects. What the window shows is the
//! runtime's: the rects of the last frame, the cached node, whether it has
//! focus. A focusable window is parked while a native approval or a daemon
//! question owns input: not drawn, no keys, no render.

use super::focus_stack::{FocusEntry, FocusStack};
use super::overlay::{Backdrop, WinChrome, paint_backdrop, paint_window};
use super::win_input::{FieldOwner, InputEvent, Outcome, edit_key};
use super::*;
use crate::lua::{
    FocusTop, RedrawMode, UiEffect, WinBackdrop, WinCall, WinCtxArgs, WinFooter, WinFrame,
    WinKeyAction, WinSpec,
};
use crate::render_tree::{LineNode, TextNode};
use crate::win_geometry::{GeometryCtx, WinId, WinRects, WinSize, solve, solve_docks};
use ratatui::layout::Position;
use std::collections::{HashMap, HashSet};

/// What the frame knows when it draws the windows. `draw.rs` fills it.
pub(crate) struct FrameGeometry {
    pub screen: Rect,
    pub cursor: Option<Position>,
    pub panels: HashMap<String, Rect>,
    /// The approval card and the input under review, while one is up.
    pub avoid: Option<Rect>,
    pub approval_active: bool,
}

/// What a cached node was rendered for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CacheKey {
    /// The snapshot generation for `redraw = "state"`, else 0.
    generation: u64,
    area: (u16, u16),
    focused: bool,
}

pub(super) struct WinState {
    pub spec: WinSpec,
    node: Option<RenderNode>,
    cache: Option<CacheKey>,
    /// Render on the next frame whatever the cache says.
    dirty: bool,
    refresh_at: Option<Instant>,
    /// The last frame that drew it.
    pub(super) rects: Option<WinRects>,
    /// The rects of its nodes with an `id`, as the last frame painted them,
    /// in paint order. The mouse hit test reads them.
    pub(super) hits: Vec<(String, Rect)>,
    visible: bool,
    /// The last frame found no place for it (its target was not on screen,
    /// or the screen too small): it takes no keys until it shows again.
    offscreen: bool,
    /// The title, footer and focused border style as the chrome paints
    /// them, built when the spec is set, not at every frame.
    chrome: ChromeCache,
}

#[derive(Default)]
struct ChromeCache {
    title: Option<LineNode>,
    footer: Option<LineNode>,
    focus_border: String,
}

impl ChromeCache {
    fn of(spec: &WinSpec) -> Self {
        let edges = spec.geometry.border.edges();
        // A label of no text is no label: it must not come back as the
        // two spaces of its padding.
        let shown = |line: &LineNode| line.spans.iter().any(|s| !s.text.is_empty());
        Self {
            title: spec
                .title
                .as_ref()
                .filter(|line| shown(line))
                .map(|line| super::overlay::edge_label(line, edges.top)),
            footer: footer_line(spec)
                .filter(shown)
                .map(|line| super::overlay::edge_label(&line, edges.bottom)),
            focus_border: super::overlay::focused_border(&spec.styles.border),
        }
    }
}

/// How often the windows rendered and how often a frame reused the node.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct WinStats {
    pub renders: u64,
    pub cache_hits: u64,
}

#[derive(Default)]
pub(super) struct Windows {
    pub wins: BTreeMap<WinId, WinState>,
    pub focus: FocusStack,
    /// The window that had focus when `on_focus`/`on_blur` last fired.
    focused: Option<WinId>,
    docks: HashMap<WinId, WinRects>,
    pub stats: WinStats,
    /// The theme generation the windows last rendered under.
    theme_generation: u64,
}

impl Windows {
    /// Forget every window, for a rebuilt VM. Panel focus stays.
    pub fn reset(&mut self) {
        self.wins.clear();
        self.docks.clear();
        self.focus.drop_windows();
        self.focused = None;
    }

    /// When a window with `refresh_ms` is due a render.
    pub fn next_wake(&self) -> Option<Instant> {
        self.wins.values().filter_map(|w| w.refresh_at).min()
    }

    /// The windows in draw order: zindex, then open order.
    fn order(&self) -> Vec<WinId> {
        let mut ids: Vec<(u16, WinId)> = self
            .wins
            .values()
            .map(|w| (w.spec.zindex, w.spec.id))
            .collect();
        ids.sort();
        ids.into_iter().map(|(_, id)| id).collect()
    }

    fn top_window(&self) -> Option<WinId> {
        self.focus.top_window()
    }

    /// The topmost window whose last frame covers `cell`, for the mouse hit
    /// test. A window off screen or hidden is no candidate.
    pub(super) fn topmost_at(&self, cell: Position) -> Option<WinId> {
        self.order().into_iter().rev().find(|id| {
            self.wins.get(id).is_some_and(|w| {
                w.visible && w.rects.is_some_and(|rects| rects.outer.contains(cell))
            })
        })
    }
}

/// What matching typed keys against a window's `keys` found.
enum KeyMatch {
    None,
    Pending,
    Exact(Box<crate::lua::WinKey>),
}

fn match_keys(keys: &[crate::lua::WinKey], typed: &[KeyChord]) -> KeyMatch {
    if let Some(key) = keys.iter().find(|k| k.sequence.0 == typed) {
        return KeyMatch::Exact(Box::new(key.clone()));
    }
    let longer = keys
        .iter()
        .any(|k| k.sequence.0.len() > typed.len() && k.sequence.0.starts_with(typed));
    if longer {
        KeyMatch::Pending
    } else {
        KeyMatch::None
    }
}

/// The widest a node wants to be, up to `most` cells.
fn natural_width(node: &RenderNode, most: u16) -> u16 {
    let w = match node {
        RenderNode::Text(t) => t
            .text
            .lines()
            .map(visual_width)
            .max()
            .unwrap_or(0)
            .max(usize::from(t.min_width.unwrap_or(0))),
        RenderNode::Line(l) => l.spans.iter().map(|s| visual_width(&s.text)).sum(),
        RenderNode::VStack(s) => s
            .children
            .iter()
            .map(|c| usize::from(natural_width(c, most)))
            .max()
            .unwrap_or(0),
        RenderNode::HStack(s) => s
            .children
            .iter()
            .map(|c| usize::from(natural_width(c, most)))
            .sum(),
        RenderNode::Card(c) => {
            let title = c.title.as_deref().map_or(0, |t| visual_width(t) + 4);
            let body = c
                .children
                .iter()
                .map(|c| usize::from(natural_width(c, most)))
                .max()
                .unwrap_or(0);
            body.saturating_add(2).max(title)
        }
        RenderNode::Link(l) => visual_width(&l.text),
        RenderNode::Tagged(t) => usize::from(natural_width(&t.child, most)),
        RenderNode::Spacer(_) => 0,
        // A picker view is content the window does not size itself by: the
        // query line wants room for a short query and the count, the list
        // for a label, a detail and a hint.
        RenderNode::PickerQuery(_) => 28,
        RenderNode::PickerList(_) => 48,
        RenderNode::PickerPreview(_) => 32,
        _ => usize::from(most),
    };
    w.min(usize::from(most)) as u16
}

/// The footer a window shows: its line, or the keys that have a `desc`.
fn footer_line(spec: &WinSpec) -> Option<LineNode> {
    match spec.footer.as_ref()? {
        WinFooter::Line(line) => Some(line.clone()),
        WinFooter::Keys => {
            let mut spans = Vec::new();
            for key in spec.keys.iter().filter(|k| k.desc.is_some()) {
                if !spans.is_empty() {
                    spans.push(TextNode {
                        fg: None,
                        bg: None,
                        id: None,
                        text: "  ".into(),
                        style: None,
                        min_width: None,
                        caret: false,
                    });
                }
                spans.push(TextNode {
                    fg: None,
                    bg: None,
                    id: None,
                    text: key.label.clone(),
                    style: Some("ui.key".into()),
                    min_width: None,
                    caret: false,
                });
                spans.push(TextNode {
                    fg: None,
                    bg: None,
                    id: None,
                    text: format!(" {}", key.desc.as_deref().unwrap_or_default()),
                    style: Some("ui.key.desc".into()),
                    min_width: None,
                    caret: false,
                });
            }
            Some(LineNode {
                id: None,
                fill: None,
                spans,
                style: None,
                align: crate::render_tree::LineAlign::Left,
            })
        }
    }
}

fn backdrop_of(spec: &WinSpec) -> Backdrop {
    match &spec.backdrop {
        WinBackdrop::None => Backdrop::None,
        WinBackdrop::Dim(p) => Backdrop::Dim(*p),
        WinBackdrop::Style(s) => Backdrop::Style(s.clone()),
    }
}

/// Render `win` for `area` unless its cached node still holds. Failures turn
/// into an error card and go to `errors` as (owner, what, message).
#[allow(clippy::too_many_arguments)]
fn ensure_node(
    lua: &UiLuaHost,
    win: &mut WinState,
    stats: &mut WinStats,
    area: (u16, u16),
    focused: bool,
    generation: u64,
    state: &mlua::Value,
    session_id: Option<&str>,
    errors: &mut Vec<(String, String, String)>,
) {
    let key = CacheKey {
        generation: if win.spec.redraw == RedrawMode::State {
            generation
        } else {
            0
        },
        area,
        focused,
    };
    if win.spec.redraw != RedrawMode::Frame
        && !win.dirty
        && win.node.is_some()
        && win.cache == Some(key)
    {
        stats.cache_hits += 1;
        return;
    }
    let args = WinCtxArgs {
        width: area.0,
        height: area.1,
        focused,
        state,
        session_id,
    };
    let node = match lua.call_win_render(&win.spec, &args) {
        Ok(node) => node,
        Err(e) => {
            let message = e.to_string();
            let id = win.spec.id.to_string();
            errors.push((
                win.spec.owner.clone(),
                format!("render of window {id}"),
                message.clone(),
            ));
            component_error_node(&format!("window {id}"), &message)
        }
    };
    stats.renders += 1;
    win.node = Some(node);
    win.cache = Some(key);
    win.dirty = false;
}

impl TuiRuntime {
    // ---- effects ---------------------------------------------------------

    /// Take up one `rb.ui.win` effect. True when the screen changes.
    pub(super) fn apply_win_effect(&mut self, effect: UiEffect) -> bool {
        let now = self.ui_now();
        let windows = &mut self.lua_ui.windows;
        match effect {
            UiEffect::WinOpen(spec) => {
                let id = spec.id;
                let refresh_at = spec.refresh_ms.map(|ms| now + Duration::from_millis(ms));
                if spec.enter() && !spec.hidden {
                    windows.focus.push_win(id);
                }
                let chrome = ChromeCache::of(&spec);
                windows.wins.insert(
                    id,
                    WinState {
                        chrome,
                        spec: *spec,
                        node: None,
                        cache: None,
                        dirty: true,
                        refresh_at,
                        rects: None,
                        hits: Vec::new(),
                        visible: false,
                        offscreen: false,
                    },
                );
            }
            UiEffect::WinUpdate(spec) => {
                let id = spec.id;
                let Some(win) = windows.wins.get_mut(&id) else {
                    // Closed since: the callbacks it registered go.
                    self.lua.forget_win_callbacks(&spec.callback_ids());
                    return false;
                };
                let kept: HashSet<String> = spec.callback_ids().into_iter().collect();
                let gone: Vec<String> = win
                    .spec
                    .callback_ids()
                    .into_iter()
                    .filter(|id| !kept.contains(id))
                    .collect();
                if win.spec.refresh_ms != spec.refresh_ms {
                    win.refresh_at = spec.refresh_ms.map(|ms| now + Duration::from_millis(ms));
                }
                let was_hidden = win.spec.hidden;
                win.spec = *spec;
                win.chrome = ChromeCache::of(&win.spec);
                win.dirty = true;
                let (focusable, hidden, enter) =
                    (win.spec.focusable, win.spec.hidden, win.spec.enter());
                if !focusable || hidden {
                    windows.focus.remove_win(id);
                } else if was_hidden && enter {
                    windows.focus.push_win(id);
                }
                self.lua.forget_win_callbacks(&gone);
            }
            UiEffect::WinShow { id, shown } => {
                let Some(win) = windows.wins.get_mut(&id) else {
                    return false;
                };
                let was_hidden = win.spec.hidden;
                win.spec.hidden = !shown;
                win.dirty = true;
                if !shown {
                    windows.focus.remove_win(id);
                } else if was_hidden && win.spec.enter() {
                    windows.focus.push_win(id);
                }
            }
            UiEffect::WinFocus(id) => {
                let Some(win) = windows.wins.get(&id) else {
                    return false;
                };
                if !win.spec.focusable || win.spec.hidden {
                    return false;
                }
                windows.focus.push_win(id);
            }
            UiEffect::WinClose(id) => return self.close_window(id),
            UiEffect::WinRedraw(id) => {
                let Some(win) = windows.wins.get_mut(&id) else {
                    return false;
                };
                win.dirty = true;
            }
            _ => return false,
        }
        true
    }

    /// The snapshot as Lua last saw it, for callbacks outside a render.
    fn last_state(&self) -> mlua::Value {
        self.lua
            .snapshot_to_value(&self.snapshot, &self.spinner_frame())
            .unwrap_or(mlua::Value::Nil)
    }

    /// Run one of window `id`'s functions with its ctx. Failures are reported.
    pub(super) fn call_win(
        &mut self,
        id: WinId,
        callback: &str,
        call: WinCall,
    ) -> Option<(CommandResult, bool)> {
        let win = self.lua_ui.windows.wins.get(&id)?;
        let owner = win.spec.owner.clone();
        let (width, height) = win
            .rects
            .map_or((0, 0), |r| (r.inner.width, r.inner.height));
        let focused = self.lua_ui.windows.top_window() == Some(id);
        let state = self.last_state();
        let session_id = self.snapshot.session_id.clone();
        let args = WinCtxArgs {
            width,
            height,
            focused,
            state: &state,
            session_id: session_id.as_deref(),
        };
        match self.lua.call_win_callback(id, callback, &args, call) {
            Ok(result) => Some(result),
            Err(e) => {
                self.report_callback_error(
                    &owner,
                    &format!("callback of window {id}"),
                    &e.to_string(),
                );
                None
            }
        }
    }

    /// Unmount window `id`: off the stack and the mirror, then its
    /// `on_close`, then its functions go. True when it was open.
    pub(super) fn close_window(&mut self, id: WinId) -> bool {
        let Some(win) = self.lua_ui.windows.wins.get(&id) else {
            return false;
        };
        let on_close = win.spec.callbacks.on_close.clone();
        if let Some(callback) = on_close {
            self.call_win(id, &callback, WinCall::Plain);
        }
        let Some(win) = self.lua_ui.windows.wins.remove(&id) else {
            return false;
        };
        self.lua_ui.windows.focus.remove_win(id);
        self.lua_ui.windows.docks.remove(&id);
        if let Ok(mut inputs) = self.lua.registries.inputs.lock() {
            inputs.drop_owner(&FieldOwner::Win(id));
        }
        if let Ok(mut scrolls) = self.lua.registries.scrolls.lock() {
            scrolls.drop_owner(&FieldOwner::Win(id));
        }
        if let Ok(mut table) = self.lua.registries.windows.lock() {
            table.specs.remove(&id);
            table.frames.remove(&id);
        }
        self.lua.forget_win_callbacks(&win.spec.callback_ids());
        // A picker the window hosted closes with it: its `on_cancel` runs,
        // so the view's state does not outlive the view.
        self.close_hosted_pickers(id);
        true
    }

    /// Finish the nodes-mode pickers window `id` hosted, newest first.
    fn close_hosted_pickers(&mut self, id: WinId) {
        let hosted: Vec<usize> = self
            .lua_ui
            .overlays
            .iter()
            .enumerate()
            .filter(|(_, o)| {
                o.spec.render == crate::lua::PickerRender::Nodes
                    && self.lua_ui.picker_hosts.get(&o.spec.id) == Some(&id)
            })
            .map(|(index, _)| index)
            .collect();
        for index in hosted.into_iter().rev() {
            self.finish_overlay(index, Some("cancel"));
        }
        self.lua_ui.picker_hosts.retain(|_, host| *host != id);
    }

    /// Take up panel focus set elsewhere, then fire `on_blur`/`on_focus` when
    /// the window with focus changed, and refresh the mirror's top.
    pub(super) fn settle_focus(&mut self) {
        let windows = &mut self.lua_ui.windows;
        windows.focus.reconcile(&mut self.surface.focus);
        let top = windows.top_window();
        let before = windows.focused;
        if top != before {
            windows.focused = top;
            for id in [before, top].into_iter().flatten() {
                if let Some(win) = self.lua_ui.windows.wins.get_mut(&id) {
                    win.dirty = true;
                }
            }
            if let Some(old) = before
                && let Some(cb) = self
                    .lua_ui
                    .windows
                    .wins
                    .get(&old)
                    .and_then(|w| w.spec.callbacks.on_blur.clone())
            {
                self.call_win(old, &cb, WinCall::Plain);
            }
            if let Some(new) = top
                && let Some(cb) = self
                    .lua_ui
                    .windows
                    .wins
                    .get(&new)
                    .and_then(|w| w.spec.callbacks.on_focus.clone())
            {
                self.call_win(new, &cb, WinCall::Plain);
            }
        }
        let top = match self.lua_ui.windows.focus.top() {
            Some(FocusEntry::Win(id)) => FocusTop::Win(*id),
            Some(FocusEntry::Panel(id)) => FocusTop::Panel(id.clone()),
            None => FocusTop::Input,
        };
        if let Ok(mut table) = self.lua.registries.windows.lock() {
            table.focus = top;
        }
    }

    /// `rb.ui.focus.panel`: the panel goes on top of the stack.
    pub(super) fn focus_panel(&mut self, panel: Option<String>) {
        match panel {
            Some(panel) => self
                .lua_ui
                .windows
                .focus
                .push_panel(panel, &mut self.surface.focus),
            None => {
                self.lua_ui.windows.focus.clear(&mut self.surface.focus);
                self.surface.mode = "insert".to_string();
            }
        }
    }

    // ---- timers ----------------------------------------------------------

    /// Arm the timers `rb.ui.defer` added since the last call.
    pub(super) fn arm_timers(&mut self) {
        let now = self.ui_now();
        let floor = if self.lua_ui.in_timers {
            self.timing().redraw_pace
        } else {
            Duration::ZERO
        };
        if let Ok(mut timers) = self.lua.registries.timers.lock() {
            timers.arm(now, floor);
            self.lua_ui.timer_due = timers.next_due();
        }
    }

    /// Run the timers that are due and the `refresh_ms` of the windows. True
    /// when something ran.
    pub(super) fn tick_windows(&mut self, now: Instant) -> bool {
        let mut changed = false;
        for win in self.lua_ui.windows.wins.values_mut() {
            if let (Some(at), Some(ms)) = (win.refresh_at, win.spec.refresh_ms)
                && at <= now
            {
                win.refresh_at = Some(now + Duration::from_millis(ms));
                win.dirty = true;
                changed = true;
            }
        }
        if self.lua_ui.timer_due.is_none_or(|at| at > now) {
            return changed;
        }
        let due = match self.lua.registries.timers.lock() {
            Ok(mut timers) => timers.take_due(now),
            Err(_) => Vec::new(),
        };
        self.lua_ui.in_timers = true;
        for timer in due {
            self.publish_input();
            if let Err(e) = self.lua.call_timer(&timer.callback) {
                self.report_callback_error(&timer.owner, "rb.ui.defer", &e.to_string());
            }
            changed = true;
        }
        // What the timers asked for shows on this frame, not the next.
        self.sync_effects();
        self.lua_ui.in_timers = false;
        changed
    }

    // ---- keys ------------------------------------------------------------

    /// The nodes-mode picker whose render nodes window `id` showed last
    /// frame. That window hosts the picker: while it has focus, the picker
    /// takes its keys, and closing the window closes the picker.
    fn hosted_picker_in(&self, id: WinId) -> Option<usize> {
        self.lua_ui.overlays.iter().position(|o| {
            o.spec.render == crate::lua::PickerRender::Nodes
                && self.lua_ui.picker_hosts.get(&o.spec.id) == Some(&id)
        })
    }

    /// The nodes-mode picker that holds the keyboard now, if any: the one
    /// the window on top of the focus stack hosts. Nothing that parks a
    /// window's keys (an approval, a question, an overlay of its own) lets
    /// it take them.
    pub(super) fn hosted_picker_with_keys(&mut self) -> Option<usize> {
        let approval_active =
            self.surface.mode == "approval" && !self.snapshot.approval.batch.is_empty();
        if approval_active
            || self.question_open()
            || self.lua_overlay_open()
            || self.native_overlay_open()
        {
            return None;
        }
        self.settle_focus();
        let top = match self.lua_ui.windows.focus.top()? {
            FocusEntry::Win(id) => {
                let win = self.lua_ui.windows.wins.get(id)?;
                if win.offscreen || win.spec.hidden {
                    return None;
                }
                *id
            }
            _ => return None,
        };
        self.hosted_picker_in(top)
    }

    /// Whether a `render = "nodes"` picker's window holds the keyboard now:
    /// the top of the focus stack hosts one, and nothing that parks a
    /// window's keys (an approval, a question, an overlay of its own) is up.
    /// A read-only look — the key path decides the same thing with
    /// [`Self::hosted_picker_with_keys`], this answers what the panels
    /// report and the cursor takes.
    pub(super) fn picker_window_focused(&self) -> bool {
        let approval_active =
            self.surface.mode == "approval" && !self.snapshot.approval.batch.is_empty();
        if approval_active
            || self.question_open()
            || self.lua_overlay_open()
            || self.native_overlay_open()
        {
            return false;
        }
        match self.lua_ui.windows.focus.top() {
            Some(FocusEntry::Win(id)) => {
                self.lua_ui
                    .windows
                    .wins
                    .get(id)
                    .is_some_and(|w| !w.offscreen && !w.spec.hidden)
                    && self.hosted_picker_in(*id).is_some()
            }
            _ => false,
        }
    }

    /// The mode the panels report (`ctx.mode`, so the statusline chip and
    /// `state.ui.mode`): the surface's own, or `picker` while a hosted
    /// picker's window holds the keyboard. The native pickers set the
    /// surface's mode themselves; a hosted one is a window, so its picker
    /// mode is what the frame says, not behavioral state.
    pub(super) fn reported_mode(&self) -> &str {
        if self.picker_window_focused() {
            "picker"
        } else {
            self.surface.mode.as_str()
        }
    }

    /// A key while a window may have focus. `None` when no window takes it,
    /// so the usual routing runs.
    pub(super) async fn route_window_key(&mut self, key: KeyEvent) -> Result<Option<LoopControl>> {
        self.settle_focus();
        // A window the last frame found no place for takes no keys.
        let windows = &self.lua_ui.windows;
        let entries: Vec<FocusEntry> = windows
            .focus
            .top_down()
            .filter(|e| match e {
                FocusEntry::Win(id) => windows.wins.get(id).is_some_and(|w| !w.offscreen),
                FocusEntry::Panel(_) => true,
            })
            .cloned()
            .collect();
        let Some(FocusEntry::Win(top)) = entries.first() else {
            return Ok(None);
        };
        let top = *top;
        if key.kind == KeyEventKind::Release {
            return Ok(Some(LoopControl::Continue));
        }
        // A `card` window answers an approval: it takes no key until the
        // keyboard rests, exactly like the native card, so a `y` the user
        // meant for the input cannot approve through it.
        let card = windows.wins.get(&top).is_some_and(|win| win.spec.card);
        if card && !self.surface.approval_quiet.admit(self.ui_now()) {
            return Ok(Some(LoopControl::Continue));
        }
        self.before_lua();
        // A `render = "nodes"` picker the focused window hosts takes every
        // key, as a native picker does: the window's own keys run again
        // once it closes. Ctrl-C cancels the picker first, the window
        // second.
        if let Some(index) = self.hosted_picker_in(top) {
            self.picker_key(index, key).await?;
            return Ok(Some(LoopControl::Continue));
        }
        let ctrl_c = key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Char('c') | KeyCode::Char('C'));
        if ctrl_c {
            self.reset_chord();
            self.close_window(top);
            self.settle_focus();
            return Ok(Some(LoopControl::Continue));
        }
        let Some(chord) = key_event_to_chord(key) else {
            return Ok(Some(LoopControl::Continue));
        };
        let mut typed = self.key_buf.as_slice().to_vec();
        typed.push(chord.clone());
        for entry in entries {
            let FocusEntry::Win(id) = entry else {
                // A panel or the input below: the usual routing.
                return Ok(None);
            };
            match self.window_key(id, &typed, &chord).await? {
                Some(control) => {
                    self.settle_focus();
                    return Ok(Some(control));
                }
                None => continue,
            }
        }
        Ok(None)
    }

    /// Route `typed` (the chord buffer and the new `chord`) to window `id`.
    /// `None` when a non-modal window lets the key through.
    async fn window_key(
        &mut self,
        id: WinId,
        typed: &[KeyChord],
        chord: &KeyChord,
    ) -> Result<Option<LoopControl>> {
        let Some(win) = self.lua_ui.windows.wins.get(&id) else {
            return Ok(None);
        };
        let spec = win.spec.clone();
        // A chord the input started goes on there: a window that lets keys
        // through does not take its next key.
        if !spec.modal()
            && !self.key_buf.as_slice().is_empty()
            && self.lua_ui.key_hint.window != Some(id)
        {
            return Ok(None);
        }
        // Its active `input` node edits before the keys route on (5.3.1).
        if self.key_buf.as_slice().is_empty()
            && let Some(control) = self.window_input_key(&spec, chord).await?
        {
            return Ok(Some(control));
        }
        let context = spec.context();
        let mut attempts = vec![typed.to_vec()];
        if typed.len() > 1 {
            attempts.push(vec![chord.clone()]);
        }
        for (i, keys) in attempts.iter().enumerate() {
            let own = match_keys(&spec.keys, keys);
            let mapped =
                self.lua
                    .registries
                    .keymaps
                    .lock()
                    .unwrap()
                    .resolve("window", Some(&context), keys);
            match (own, mapped) {
                (KeyMatch::Exact(key), _) => {
                    if matches!(key.action, WinKeyAction::Unbound) {
                        return self.unbound_window_key(&spec, chord, false).await;
                    }
                    self.reset_chord();
                    return self
                        .run_window_key(&spec, key.action, &key.label)
                        .await
                        .map(Some);
                }
                (_, KeyResolution::Match(binding)) => {
                    self.reset_chord();
                    self.mark_dirty(id);
                    return self.dispatch_action(binding.action).await.map(Some);
                }
                (KeyMatch::Pending, _) | (_, KeyResolution::Pending) if i == 0 => {
                    self.push_chord(chord.clone());
                    self.lua_ui.key_hint.window = Some(id);
                    self.chord_is_pending();
                    return Ok(Some(LoopControl::Continue));
                }
                _ => {}
            }
        }
        self.unbound_window_key(&spec, chord, true).await
    }

    pub(super) fn mark_dirty(&mut self, id: WinId) {
        if let Some(win) = self.lua_ui.windows.wins.get_mut(&id) {
            win.dirty = true;
        }
    }

    /// A key window `spec` binds to nothing. `esc_closes` is false when the
    /// key table unbinds Esc with `false`.
    async fn unbound_window_key(
        &mut self,
        spec: &WinSpec,
        chord: &KeyChord,
        esc_closes: bool,
    ) -> Result<Option<LoopControl>> {
        let id = spec.id;
        // A chord this window started ends here. One the input started goes
        // on below, with the key that passes through.
        if self.lua_ui.key_hint.window == Some(id) {
            self.reset_chord();
        }
        let esc = chord.key == "esc" && !chord.ctrl && !chord.alt && !chord.shift;
        let owner = FieldOwner::Win(id);
        let cancel = esc
            .then(|| self.lua.registries.inputs.lock().ok()?.cancel(&owner))
            .flatten();
        if let Some(ev) = cancel {
            self.reset_chord();
            let control = self.fire_input(&owner, &ev).await?;
            if esc_closes && !spec.binds_esc() {
                self.close_window(id);
            }
            return Ok(Some(control));
        }
        if esc && esc_closes && !spec.binds_esc() {
            self.reset_chord();
            self.close_window(id);
            return Ok(Some(LoopControl::Continue));
        }
        if let Some(cb) = &spec.callbacks.on_key {
            let notation = chord.notation();
            let char = chord_to_char(chord);
            if let Some((result, true)) = self.call_win(
                id,
                cb,
                WinCall::Key {
                    key: &notation,
                    char,
                },
            ) {
                self.reset_chord();
                self.mark_dirty(id);
                let (control, deferred) = self.apply_command_result(result).await?;
                if let Some(action) = deferred {
                    return Box::pin(self.dispatch_action(action)).await.map(Some);
                }
                return Ok(Some(control));
            }
        }
        if spec.modal() {
            self.reset_chord();
            Ok(Some(LoopControl::Continue))
        } else {
            Ok(None)
        }
    }

    async fn run_window_key(
        &mut self,
        spec: &WinSpec,
        action: WinKeyAction,
        label: &str,
    ) -> Result<LoopControl> {
        let id = spec.id;
        self.mark_dirty(id);
        match action {
            WinKeyAction::Close | WinKeyAction::Action(UiAction::CancelOrExit) => {
                self.close_window(id);
                Ok(LoopControl::Continue)
            }
            WinKeyAction::Action(action) => self.dispatch_action(action).await,
            WinKeyAction::Call(callback) => {
                let Some((result, _)) = self.call_win(id, &callback, WinCall::Plain) else {
                    let _ = label;
                    return Ok(LoopControl::Continue);
                };
                let (control, deferred) = self.apply_command_result(result).await?;
                if let Some(action) = deferred {
                    return Box::pin(self.dispatch_action(action)).await;
                }
                Ok(control)
            }
            WinKeyAction::Unbound => Ok(LoopControl::Continue),
        }
    }

    /// `chord` for window `spec`'s active `input` node: the editor keys of
    /// 5.3.1. A `keys` entry for exactly this chord, or a `window` keymap
    /// binding in the window's context, wins unless the chord types a
    /// character. `None` when the key routes on.
    async fn window_input_key(
        &mut self,
        spec: &WinSpec,
        chord: &KeyChord,
    ) -> Result<Option<LoopControl>> {
        let owner = FieldOwner::Win(spec.id);
        let Some(key) = edit_key(chord) else {
            return Ok(None);
        };
        let typed = matches!(key, super::win_input::EditKey::Insert(_));
        if !typed {
            if spec
                .keys
                .iter()
                .any(|k| k.sequence.0.len() == 1 && k.sequence.0[0] == *chord)
            {
                return Ok(None);
            }
            // A `window` keymap binding for this chord, in the window's
            // context or mode-global, wins too, as a panel's own binding
            // does for its field: the key route below dispatches it.
            let context = spec.context();
            let bound = {
                let keymaps = self.lua.registries.keymaps.lock().unwrap();
                matches!(
                    keymaps.resolve("window", Some(&context), std::slice::from_ref(chord)),
                    KeyResolution::Match(_)
                )
            };
            if bound {
                return Ok(None);
            }
        }
        self.field_key(&owner, key).await
    }

    /// Apply an editor key to `owner`'s active field and fire its event.
    /// `None` when the owner has no active field or the key is not the
    /// editor's there.
    pub(super) async fn field_key(
        &mut self,
        owner: &FieldOwner,
        key: super::win_input::EditKey,
    ) -> Result<Option<LoopControl>> {
        let applied = match self.lua.registries.inputs.lock() {
            Ok(mut inputs) => inputs.key(owner, key),
            Err(_) => None,
        };
        let Some((outcome, ev)) = applied else {
            return Ok(None);
        };
        match outcome {
            Outcome::NotMine => Ok(None),
            Outcome::Handled => Ok(Some(LoopControl::Continue)),
            Outcome::Changed | Outcome::Submit => self.fire_input(owner, &ev).await.map(Some),
        }
    }

    /// Bracketed paste into the active field of whatever holds the keys.
    /// False when no field takes it, so the paste routes as before.
    pub(super) async fn field_paste(&mut self, text: &str) -> Result<bool> {
        let Some(owner) = self.field_owner_with_keys() else {
            return Ok(false);
        };
        let ev = match self.lua.registries.inputs.lock() {
            Ok(mut inputs) => inputs.paste(&owner, text),
            Err(_) => None,
        };
        if let Some(ev) = ev {
            self.fire_input(&owner, &ev).await?;
        }
        Ok(true)
    }

    /// The window or panel on top of the focus stack, when it holds the keys
    /// now (nothing parks it) and has an active field.
    pub(super) fn field_owner_with_keys(&mut self) -> Option<FieldOwner> {
        self.settle_focus();
        let approval_active =
            self.surface.mode == "approval" && !self.snapshot.approval.batch.is_empty();
        if approval_active || self.question_open() || self.native_overlay_open() {
            return None;
        }
        // The modes that own every key (search, code-block selection, the
        // pickers) keep them: a field takes keys only where typing would
        // reach the input anyway.
        if self.surface.mode != "insert" && self.surface.mode != "normal" {
            return None;
        }
        let owner = match self.lua_ui.windows.focus.top()? {
            FocusEntry::Win(id) => {
                let win = self.lua_ui.windows.wins.get(id)?;
                if win.offscreen || win.spec.hidden {
                    return None;
                }
                FieldOwner::Win(*id)
            }
            FocusEntry::Panel(id) => FieldOwner::Panel(id.clone()),
        };
        let inputs = self.lua.registries.inputs.lock().ok()?;
        inputs.active(&owner).is_some().then_some(owner)
    }

    /// Hand `ev` to its owner's `on_input` and apply what it returns.
    pub(super) async fn fire_input(
        &mut self,
        owner: &FieldOwner,
        ev: &InputEvent,
    ) -> Result<LoopControl> {
        let result = match owner {
            FieldOwner::Win(id) => {
                let Some(cb) = self
                    .lua_ui
                    .windows
                    .wins
                    .get(id)
                    .and_then(|w| w.spec.callbacks.on_input.clone())
                else {
                    return Ok(LoopControl::Continue);
                };
                self.call_win(*id, &cb, WinCall::Input(ev))
                    .map(|(result, _)| result)
            }
            FieldOwner::Panel(panel) => {
                let (cb, owner_key) = {
                    let panels = self.lua.registries.panels.lock().unwrap();
                    let Some(spec) = panels.get(panel) else {
                        return Ok(LoopControl::Continue);
                    };
                    let Some(cb) = spec.on_input_id.clone() else {
                        return Ok(LoopControl::Continue);
                    };
                    (cb, spec.source.clone())
                };
                self.before_lua();
                let state = self.last_state();
                match self.lua.call_panel_input(&cb, panel, &state, ev) {
                    Ok(result) => Some(result),
                    Err(e) => {
                        self.report_callback_error(
                            &owner_key,
                            &format!("on_input of panel {panel}"),
                            &e.to_string(),
                        );
                        None
                    }
                }
            }
        };
        let Some(result) = result else {
            return Ok(LoopControl::Continue);
        };
        let (control, deferred) = self.apply_command_result(result).await?;
        if let Some(action) = deferred {
            return Box::pin(self.dispatch_action(action)).await;
        }
        Ok(control)
    }

    /// A key while a panel with an active field is on top of the focus
    /// stack: its editor keys, unless the panel's keymap context binds this
    /// exact chord. Esc fires `cancel` and routes on. `None` routes on.
    pub(super) async fn route_panel_field_key(
        &mut self,
        key: KeyEvent,
    ) -> Result<Option<LoopControl>> {
        if key.kind == KeyEventKind::Release || !self.key_buf.as_slice().is_empty() {
            return Ok(None);
        }
        let Some(owner @ FieldOwner::Panel(_)) = self.field_owner_with_keys() else {
            return Ok(None);
        };
        let FieldOwner::Panel(panel) = &owner else {
            return Ok(None);
        };
        let Some(chord) = key_event_to_chord(key) else {
            return Ok(None);
        };
        if chord.key == "esc" && !chord.ctrl && !chord.alt && !chord.shift {
            let ev = self
                .lua
                .registries
                .inputs
                .lock()
                .ok()
                .and_then(|i| i.cancel(&owner));
            if let Some(ev) = ev {
                self.fire_input(&owner, &ev).await?;
            }
            return Ok(None);
        }
        let Some(edit) = edit_key(&chord) else {
            return Ok(None);
        };
        if !matches!(edit, super::win_input::EditKey::Insert(_)) {
            let bound = {
                let keymaps = self.lua.registries.keymaps.lock().unwrap();
                matches!(
                    keymaps.resolve(&self.surface.mode, Some(panel), std::slice::from_ref(&chord)),
                    KeyResolution::Match(ref b) if b.key.context.as_deref() == Some(panel.as_str())
                )
            };
            if bound {
                return Ok(None);
            }
        }
        self.field_key(&owner, edit).await
    }

    /// The keys that can follow `typed` in window `id`: its own sequences
    /// and the `window` keymap mode in its context.
    pub(super) fn window_continuations(
        &self,
        id: WinId,
        typed: &[KeyChord],
    ) -> Option<(String, Vec<crate::keymap::Continuation>)> {
        let win = self.lua_ui.windows.wins.get(&id)?;
        let context = win.spec.context();
        let mut found: BTreeMap<String, crate::keymap::Continuation> = self
            .lua
            .registries
            .keymaps
            .lock()
            .unwrap()
            .continuations("window", Some(&context), typed)
            .into_iter()
            .map(|c| (c.key.clone(), c))
            .collect();
        for key in &win.spec.keys {
            let seq = &key.sequence.0;
            if seq.len() <= typed.len() || !seq.starts_with(typed) {
                continue;
            }
            let next = seq[typed.len()].notation();
            let entry = found
                .entry(next.clone())
                .or_insert_with(|| crate::keymap::Continuation {
                    key: next,
                    action: None,
                    desc: None,
                    more: 0,
                });
            if seq.len() == typed.len() + 1 {
                entry.action = Some(match &key.action {
                    WinKeyAction::Close => "close".to_string(),
                    WinKeyAction::Call(_) => "function".to_string(),
                    WinKeyAction::Action(_) | WinKeyAction::Unbound => key.label.clone(),
                });
                entry.desc = key.desc.clone();
            } else {
                entry.more += 1;
            }
        }
        Some((context, found.into_values().collect()))
    }

    // ---- frame -----------------------------------------------------------

    /// Before the layout solves: the area the layout gets, with the docked
    /// windows' edges taken off. Their rects wait for `draw_windows`.
    pub(crate) fn solve_window_docks(&mut self, screen: Rect, approval_active: bool) -> Rect {
        let windows = &mut self.lua_ui.windows;
        windows.docks.clear();
        let order = windows.order();
        let docks: Vec<(WinId, &crate::win_geometry::WinGeometry)> = order
            .iter()
            .filter_map(|id| windows.wins.get(id))
            .filter(|w| w.spec.geometry.dock.is_some() && !w.spec.hidden)
            .map(|w| (w.spec.id, &w.spec.geometry))
            .collect();
        if docks.is_empty() {
            return screen;
        }
        let (area, rects) = solve_docks(screen, &docks, approval_active);
        windows.docks = rects.into_iter().collect();
        area
    }

    /// Draw every window bottom up (zindex, then open order), and publish
    /// the frame's geometry for `rb.ui.win.info`, `rb.ui.screen`,
    /// `rb.ui.cursor_pos` and `rb.ui.panel.rect`.
    pub(crate) fn draw_windows(
        &mut self,
        frame: &mut ratatui::Frame,
        geo: &FrameGeometry,
        state: &mlua::Value,
    ) {
        self.settle_focus();
        // A theme change restyles what the windows rendered: each renders
        // once more.
        let theme_generation = self.lua.registries.themes.lock().unwrap().generation();
        if theme_generation != self.lua_ui.windows.theme_generation {
            self.lua_ui.windows.theme_generation = theme_generation;
            for win in self.lua_ui.windows.wins.values_mut() {
                win.dirty = true;
            }
        }
        let parked = geo.approval_active || self.question_open();
        let generation = self.snapshot.generation();
        let session_id = self.snapshot.session_id.clone();
        let top = self.lua_ui.windows.top_window();
        let order = self.lua_ui.windows.order();
        let mut solved: HashMap<WinId, Rect> = self
            .lua_ui
            .windows
            .wins
            .iter()
            .filter_map(|(id, w)| Some((*id, w.rects?.outer)))
            .collect();
        let mut errors = Vec::new();
        let mut resized = Vec::new();
        for id in order {
            let Some(mut win) = self.lua_ui.windows.wins.remove(&id) else {
                continue;
            };
            let skip = win.spec.hidden || (parked && win.spec.focusable);
            if skip {
                win.visible = false;
                solved.remove(&id);
                self.lua_ui.windows.wins.insert(id, win);
                continue;
            }
            let focused = top == Some(id);
            let geometry = win.spec.geometry.clone();
            let fit =
                matches!(geometry.width, WinSize::Fit) || matches!(geometry.height, WinSize::Fit);
            let stats = &mut self.lua_ui.windows.stats;
            let rects = if geometry.dock.is_some() {
                self.lua_ui
                    .windows
                    .docks
                    .get(&id)
                    .copied()
                    .unwrap_or_default()
            } else {
                let ctx = GeometryCtx {
                    screen: geo.screen,
                    cursor: geo.cursor,
                    panels: &geo.panels,
                    wins: &solved,
                    avoid: geo.avoid,
                };
                let lua = &self.lua;
                let win_ref = &mut win;
                let errors_ref = &mut errors;
                let session = session_id.as_deref();
                let inputs = &self.lua.registries.inputs;
                solve(&geometry, &ctx, |w, h| {
                    ensure_node(
                        lua,
                        win_ref,
                        stats,
                        (w, h),
                        focused,
                        generation,
                        state,
                        session,
                        errors_ref,
                    );
                    let node = win_ref.node.as_ref().expect("rendered");
                    let width = natural_width(node, w).max(1);
                    let height =
                        super::win_input::measure_scope(inputs, FieldOwner::Win(id), || {
                            super::render::preferred_height(node, width)
                        });
                    (width, height)
                })
            };
            win.offscreen = !rects.is_visible();
            if !rects.is_visible() {
                win.visible = false;
                win.rects = None;
                win.hits.clear();
                solved.remove(&id);
                self.lua_ui.windows.wins.insert(id, win);
                continue;
            }
            let inner = (rects.inner.width, rects.inner.height);
            if let Some(before) = win.rects
                && (before.inner.width, before.inner.height) != inner
                && let Some(cb) = win.spec.callbacks.on_resize.clone()
            {
                if fit {
                    // A fit window rendered to find its size: it hears of
                    // the size before the next frame renders it.
                    resized.push(id);
                } else {
                    // Before the render, so the render sees the new size.
                    win.rects = Some(rects);
                    self.lua_ui.windows.wins.insert(id, win);
                    self.call_win(id, &cb, WinCall::Plain);
                    let Some(back) = self.lua_ui.windows.wins.remove(&id) else {
                        // The callback closed it.
                        solved.remove(&id);
                        continue;
                    };
                    win = back;
                    win.dirty = true;
                }
            }
            if !fit {
                let stats = &mut self.lua_ui.windows.stats;
                ensure_node(
                    &self.lua,
                    &mut win,
                    stats,
                    inner,
                    focused,
                    generation,
                    state,
                    session_id.as_deref(),
                    &mut errors,
                );
            }
            solved.insert(id, rects.outer);
            win.rects = Some(rects);
            win.visible = true;
            if win.spec.card {
                // A Lua card drew again: whatever fallback card drew under
                // it no longer holds the keys.
                self.surface.approval_fallback = false;
            }
            let (cursor, hits) = self.paint_win(frame, &win, &rects, focused, geo);
            win.hits = hits;
            if focused && let Some(cell) = cursor {
                // A focused window field keeps the terminal's own shape.
                super::inspection::cursor(super::inspection::CursorOwner::Screen, cell, None);
            }
            self.lua_ui.windows.wins.insert(id, win);
        }
        for (owner, what, message) in errors {
            self.report_callback_error(&owner, &what, &message);
        }
        // A fit window hears of the new size before the next frame renders it.
        for id in resized {
            if let Some(cb) = self
                .lua_ui
                .windows
                .wins
                .get(&id)
                .and_then(|w| w.spec.callbacks.on_resize.clone())
            {
                self.call_win(id, &cb, WinCall::Plain);
                self.mark_dirty(id);
            }
        }
        self.publish_frame(geo);
    }

    /// Paint `win`. The screen cell of its active input's cursor when it
    /// drew one, and the rects of its nodes with an `id` (paint order) for
    /// the mouse hit test.
    fn paint_win(
        &self,
        frame: &mut ratatui::Frame,
        win: &WinState,
        rects: &WinRects,
        focused: bool,
        geo: &FrameGeometry,
    ) -> (Option<Position>, Vec<(String, Rect)>) {
        let spec = &win.spec;
        let themes = self.lua.registries.themes.lock().unwrap();
        let backdrop = backdrop_of(spec);
        if backdrop != Backdrop::None {
            paint_backdrop(
                frame,
                geo.screen,
                &backdrop,
                &spec.styles.backdrop,
                geo.avoid,
                &themes,
            );
        }
        let chrome = WinChrome {
            border: &spec.geometry.border,
            title: win.chrome.title.as_ref(),
            title_pos: spec.title_pos,
            footer: win.chrome.footer.as_ref(),
            footer_pos: spec.footer_pos,
            normal: &spec.styles.normal,
            border_style: &spec.styles.border,
            title_style: &spec.styles.title,
            footer_style: &spec.styles.footer,
            focused,
            focus_border: Some(&win.chrome.focus_border),
            padded: true,
        };
        let label = spec.name.clone().unwrap_or_else(|| spec.id.to_string());
        super::inspection::region("window", &label, rects.outer);
        // A blended window paints as usual, then moves toward these cells.
        let under =
            (spec.blend > 0).then(|| super::overlay::cells_under(frame.buffer_mut(), rects.outer));
        paint_window(frame, rects, &chrome, &themes);
        let fade = |frame: &mut ratatui::Frame| {
            if let Some(under) = &under {
                super::overlay::blend_toward(frame.buffer_mut(), rects.outer, under, spec.blend);
            }
        };
        let Some(node) = win.node.as_ref().filter(|_| !rects.inner.is_empty()) else {
            fade(frame);
            return (None, Vec::new());
        };
        let owner = FieldOwner::Win(spec.id);
        let (((), cursor), hits) =
            super::scroll::scope(&self.lua.registries.scrolls, owner.clone(), true, || {
                super::win_input::paint_scope(&self.lua.registries.inputs, owner, || {
                    super::picker_nodes::in_window(spec.id, || {
                        let mut floats = Vec::new();
                        super::render::render_node_collecting(
                            node.clone(),
                            frame,
                            rects.inner,
                            &themes,
                            &mut floats,
                        );
                        super::draw_floats(frame, rects.inner, &themes, &mut floats);
                    })
                })
            });
        fade(frame);
        (cursor, hits)
    }

    /// The last frame's geometry, where the `rb.ui` mirrors read it.
    /// A frame that draws no window: every open window is hidden or parked.
    /// Mark them undrawn and publish the mirrors, with no geometry built.
    pub(crate) fn windows_idle(
        &mut self,
        screen: Rect,
        cursor: Option<Position>,
        panel_ids: &[(String, Rect)],
    ) {
        if !self.lua_ui.windows.wins.is_empty() {
            self.settle_focus();
            for win in self.lua_ui.windows.wins.values_mut() {
                win.visible = false;
            }
        }
        let top = self.lua_ui.windows.top_window();
        let Ok(mut table) = self.lua.registries.windows.lock() else {
            return;
        };
        table.screen = (screen.width, screen.height);
        table.cursor = cursor;
        let drawn = panel_ids.iter().filter(|(_, rect)| !rect.is_empty());
        let same = drawn.clone().count() == table.panels.len()
            && drawn
                .clone()
                .all(|(id, rect)| table.panels.get(id) == Some(rect));
        if !same {
            table.panels = drawn.cloned().collect();
        }
        for id in self.lua_ui.windows.wins.keys() {
            table.frames.insert(
                *id,
                WinFrame {
                    rects: None,
                    visible: false,
                    focused: top == Some(*id),
                },
            );
        }
        let open = &self.lua_ui.windows.wins;
        table.frames.retain(|id, _| open.contains_key(id));
    }

    fn publish_frame(&mut self, geo: &FrameGeometry) {
        let top = self.lua_ui.windows.top_window();
        let Ok(mut table) = self.lua.registries.windows.lock() else {
            return;
        };
        table.screen = (geo.screen.width, geo.screen.height);
        table.cursor = geo.cursor;
        if table.panels != geo.panels {
            table.panels.clone_from(&geo.panels);
        }
        for (id, win) in &self.lua_ui.windows.wins {
            table.frames.insert(
                *id,
                WinFrame {
                    rects: win.rects.filter(|_| win.visible),
                    visible: win.visible,
                    focused: top == Some(*id),
                },
            );
        }
        let open = &self.lua_ui.windows.wins;
        table.frames.retain(|id, _| open.contains_key(id));
    }

    /// Whether a modal window has focus and takes the keys now.
    pub(super) fn focused_window_is_modal(&mut self) -> bool {
        self.settle_focus();
        let approval_active =
            self.surface.mode == "approval" && !self.snapshot.approval.batch.is_empty();
        !approval_active
            && !self.question_open()
            && self
                .lua_ui
                .windows
                .top_window()
                .and_then(|id| self.lua_ui.windows.wins.get(&id))
                .is_some_and(|w| w.spec.modal())
    }

    /// Whether a window on top of the focus stack takes the keys now, so the
    /// input's popup stays down.
    pub(super) fn window_has_keys(&self) -> bool {
        self.lua_ui
            .windows
            .top_window()
            .and_then(|id| self.lua_ui.windows.wins.get(&id))
            .is_some_and(|w| !w.offscreen && !w.spec.hidden)
    }

    /// Whether this frame draws any window: one that is shown and, while an
    /// approval or a question parks the focusable ones (`parked`), one that
    /// takes no focus.
    pub(super) fn windows_will_draw(&self, parked: bool) -> bool {
        self.lua_ui
            .windows
            .wins
            .values()
            .any(|w| !(w.spec.hidden || parked && w.spec.focusable))
    }

    /// Whether a native overlay is up: a modal of `surface.modal_stack`. It
    /// draws over the windows and takes the keys.
    pub(super) fn native_overlay_open(&self) -> bool {
        !self.surface.modal_stack.is_empty()
    }

    /// Whether a window the last frame drew lies over `rect`: the transcript
    /// then does not take the mouse, as under a panel float.
    pub(super) fn windows_cover(&self, rect: Rect) -> bool {
        self.lua_ui.windows.wins.values().any(|w| {
            w.visible
                && w.rects
                    .is_some_and(|r| !r.outer.intersection(rect).is_empty())
        })
    }

    #[cfg(test)]
    pub(crate) fn win_stats(&self) -> WinStats {
        self.lua_ui.windows.stats
    }

    #[cfg(test)]
    pub(crate) fn window_count(&self) -> usize {
        self.lua_ui.windows.wins.len()
    }

    #[cfg(test)]
    pub(crate) fn focused_window(&self) -> Option<WinId> {
        self.lua_ui.windows.top_window()
    }
}
