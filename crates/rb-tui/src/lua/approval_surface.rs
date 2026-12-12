//! The `approval` surface's driver: the card's Lua side. The runtime's
//! draw path asks with plain data and paints what comes back — the rows
//! the built-in card of `rb.ui.cards.approval` drew through the
//! `approval.render` hook chain, or nothing, when a replacement owns the
//! card. The fallback card is the runtime's own: a broken Lua card can
//! never leave the user without an answer.
//!
//! The chain goes through the wrapper ([`crate::surface::call_hook`]): a
//! module absent (a host without the runtime UI) is silent — the fallback
//! card is the whole card there — while a module that exists and fails is
//! accounted like the wrapper accounts its own, and three failures in a
//! row disable it for the rest of the build, leaving the fallback card.
//!
//! The replacement is called directly, not through a chain: `show`,
//! `update` and `hide` are the card's own lifecycle, and what they get is
//! a `card` handle — the rect the native card would occupy, an `answer`
//! that is `rb.ui.approval.answer` bound to the card's id, and a `close`
//! that hands this one card back to the native one.

use super::*;
use crate::runtime::approval_card::{CardContent, Part};
use crate::surface::{FinishedCall, call_hook, hook_identity};
use crate::win_geometry::WinBorder;
use mlua::Function;
use ratatui::layout::Rect;
use std::time::Duration;

/// What one drawn card was drawn from.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct ApprovalCardKey {
    vm: u64,
    width: u16,
    highlights: u64,
    options: u64,
    hooks: u64,
}

/// The cards the Lua side drew lately (the height pass and the draw pass
/// ask for the same one, at a width or two), the vm of the frame being
/// drawn, and how many draws Lua made.
#[derive(Default)]
pub(super) struct ApprovalCardCache {
    in_frame: bool,
    vm: Option<Option<Arc<(serde_json::Value, u64)>>>,
    /// The vm built for the last revision, kept across frames: a card
    /// nothing changed under is not serialized and hashed again.
    by_rev: Option<(ApprovalVmRev, Arc<(serde_json::Value, u64)>)>,
    cards: Vec<(ApprovalCardKey, Arc<CardContent>)>,
    renders: u64,
    vm_builds: u64,
}

/// What the front card's vm depends on, without walking it: the snapshot's
/// serialization generation (the args and the preview live in the snapshot,
/// and any change to it moves the generation) and the card's own state
/// outside the snapshot. Equal revisions mean an equal vm.
#[derive(Clone, PartialEq, Eq, Debug)]
pub(crate) struct ApprovalVmRev {
    pub(crate) generation: u64,
    pub(crate) expanded: bool,
    pub(crate) details: bool,
    pub(crate) grant: crate::state::ApprovalGrantChoice,
    pub(crate) text: crate::state::ApprovalText,
    pub(crate) feedback: Option<String>,
}

/// The most rows one card may hold, the most spans one row may hold, and
/// the most bytes of text in one row, from whatever the module returned. A
/// card holds all of a call: the daemon's preview is at most 4000 lines,
/// which wrap to a few rows each. A card cut at the limit says so on its
/// last row.
const MAX_ROWS: usize = 20_000;
const MAX_SPANS: usize = 64;
const MAX_ROW_BYTES: usize = 4096;

/// The spans of one row as the module drew them: a string is one plain
/// span in `ui.text`, a table a `{ text, style }` pair. Answers the cells
/// before the first span marked `caret = true`, a text field's caret.
fn spans_from_lua(value: Value, out: &mut Vec<Part>) -> Option<usize> {
    let mut bytes = 0usize;
    let mut caret = None;
    match value {
        Value::Nil => {}
        Value::String(text) => out.push((
            crate::runtime::render::clean_text(
                text.to_str().map(|s| s.to_string()).unwrap_or_default(),
            ),
            "ui.text".to_string(),
        )),
        Value::Table(list) => {
            for slot in 1..=MAX_SPANS {
                let span: Value = match list.raw_get(slot) {
                    Ok(Value::Nil) | Err(_) => break,
                    Ok(span) => span,
                };
                let part = match span {
                    Value::String(text) => (
                        crate::runtime::render::clean_text(
                            text.to_str().map(|s| s.to_string()).unwrap_or_default(),
                        ),
                        "ui.text".to_string(),
                    ),
                    Value::Table(span) => {
                        let Ok(Value::String(text)) = span.get::<Value>("text") else {
                            continue;
                        };
                        if caret.is_none()
                            && span.get::<Option<bool>>("caret").ok().flatten() == Some(true)
                        {
                            // The cells the row paints before it. The text is
                            // cleaned as it is read, so what is measured is
                            // what paints: a tab is spaces, and a line break
                            // (kept by the editor and a paste) paints nothing.
                            caret =
                                Some(out.iter().map(|(text, _)| crate::text::width(text)).sum());
                        }
                        let style = span
                            .get::<Option<String>>("style")
                            .ok()
                            .flatten()
                            .filter(|style| !style.is_empty())
                            .unwrap_or_else(|| "ui.text".to_string());
                        (
                            crate::runtime::render::clean_text(
                                text.to_str().map(|s| s.to_string()).unwrap_or_default(),
                            ),
                            style,
                        )
                    }
                    _ => continue,
                };
                bytes += part.0.len();
                if bytes > MAX_ROW_BYTES {
                    break;
                }
                out.push(part);
            }
        }
        _ => {}
    }
    caret
}

/// One row list (`children`) as the module drew it, and the first caret
/// in it as its row and the cells before it.
fn rows_from_lua(value: Value) -> (Vec<Vec<Part>>, Option<(usize, usize)>) {
    let Value::Table(list) = value else {
        return (Vec::new(), None);
    };
    let mut rows = Vec::new();
    let mut caret = None;
    for slot in 1..=MAX_ROWS {
        let row: Value = match list.raw_get(slot) {
            Ok(Value::Nil) | Err(_) => break,
            Ok(row) => row,
        };
        let mut spans = Vec::new();
        if let Some(cells) = spans_from_lua(row, &mut spans)
            && caret.is_none()
        {
            caret = Some((rows.len(), cells));
        }
        rows.push(spans);
    }
    if !matches!(list.raw_get::<Value>(MAX_ROWS + 1), Ok(Value::Nil) | Err(_)) {
        rows.push(vec![(
            "… more rows than the card can hold are not shown".to_string(),
            "ui.approval.more".to_string(),
        )]);
    }
    (rows, caret)
}

/// The border the module named, `rounded` for anything else.
fn border_from_lua(value: Value) -> WinBorder {
    let name = match &value {
        Value::String(text) => text.to_str().map(|s| s.to_string()).unwrap_or_default(),
        _ => String::new(),
    };
    match name.as_str() {
        "plain" => WinBorder::Plain,
        "double" => WinBorder::Double,
        "thick" => WinBorder::Thick,
        "none" => WinBorder::None,
        _ => WinBorder::Rounded,
    }
}

/// The card the module drew, or `None` for anything the contract does not
/// name — the caller draws the fallback card, so a card that is not a
/// table of rows invites no approval.
fn card_from_lua(drawn: Value) -> Option<CardContent> {
    let Value::Table(card) = drawn else {
        return None;
    };
    let title: Option<String> = card.get("title").ok()?;
    let title_right: Option<String> = card.get("title_right").ok()?;
    let warn: Option<bool> = card.get("warn").ok()?;
    let border = border_from_lua(card.get::<Value>("border").ok()?);
    let body_start: Option<i64> = card.get("body_start").ok()?;
    // A card that does not say whether it offered the always line is
    // treated as one that did: the reviewable gate then demands the room
    // the line needs, and uncertainty refuses rather than approves.
    let always: Option<bool> = card.get("always").ok()?;
    let (rows, caret) = rows_from_lua(card.get::<Value>("children").ok()?);
    let mut footer = Vec::new();
    spans_from_lua(card.get::<Value>("footer").ok()?, &mut footer);
    let body_start = body_start
        .filter(|at| *at >= 1)
        .map(|at| (at as usize).saturating_sub(1))
        .unwrap_or(0)
        .min(rows.len());
    Some(CardContent {
        title: title.unwrap_or_default(),
        title_right: title_right.unwrap_or_default(),
        rows,
        footer,
        warn_border: warn.unwrap_or(false),
        border,
        always_offered: always.unwrap_or(true),
        body_start,
        caret,
    })
}

/// The module of the built-in card, or `None` when the host does not ship
/// the runtime UI: a require that answers "not found" is a bare host, not
/// a failure, and draws the fallback card silently. Any other require
/// error — a file that does not parse — is the caller's to report.
fn builtin_module(lua: &Lua) -> Result<Option<(Table, Function)>, String> {
    let module: Result<Table, _> = lua.load(r#"return require("rb.ui.cards.approval")"#).eval();
    let module = match module {
        Ok(module) => module,
        Err(error) => {
            let message = error.to_string();
            if message.contains("not found") {
                return Ok(None);
            }
            return Err(message);
        }
    };
    let builtin: Option<Function> = module.get("builtin").map_err(|error| error.to_string())?;
    match builtin {
        Some(builtin) => Ok(Some((module, builtin))),
        None => Err("the module declares no builtin card".to_string()),
    }
}

impl UiLuaHost {
    /// The approval card as the module drew it for `vm_json` at `width`:
    /// the built-in Lua card through the `approval.render` hook chain. The
    /// chain, its cache and its accounting are the wrapper's; what this
    /// adds is the module's own failure rule — a module that is missing is
    /// a bare host (silent `None`), and one that exists but answers no
    /// card, raise or garbage, is reported and after three failures in a
    /// row left alone for the rest of the build. `None` draws the fallback
    /// card.
    pub(crate) fn approval_card(
        &self,
        vm_json: &serde_json::Value,
        vm_hash: u64,
        width: u16,
    ) -> Option<Arc<CardContent>> {
        let key = self.approval_card_key(vm_hash, width)?;
        {
            let cache = self.approval_cards.lock().ok()?;
            if let Some((_, card)) = cache.cards.iter().find(|(held, _)| *held == key) {
                return Some(card.clone());
            }
        }
        let card = Arc::new(self.approval_card_uncached(vm_json, width)?);
        let mut cache = self.approval_cards.lock().ok()?;
        cache.renders += 1;
        if cache.cards.len() >= 4 {
            cache.cards.remove(0);
        }
        cache.cards.push((key, card.clone()));
        Some(card)
    }

    /// What a drawn card depends on besides the vm and the width: the
    /// highlights, the options and the hooks. Any of them moving draws the
    /// card again.
    fn approval_card_key(&self, vm_hash: u64, width: u16) -> Option<ApprovalCardKey> {
        Some(ApprovalCardKey {
            vm: vm_hash,
            width,
            highlights: self.registries.themes.lock().ok()?.generation(),
            options: self.options.patch_generation(),
            hooks: self.registries.surfaces.lock().ok()?.generation(),
        })
    }

    /// A frame begins: the vm is built once for all of it.
    pub(crate) fn approval_begin_frame(&self) {
        if let Ok(mut cache) = self.approval_cards.lock() {
            cache.in_frame = true;
            cache.vm = None;
        }
    }

    /// The frame is done: what changes the card next is the runtime's, so
    /// the frame's vm goes.
    pub(crate) fn approval_end_frame(&self) {
        if let Ok(mut cache) = self.approval_cards.lock() {
            cache.in_frame = false;
            cache.vm = None;
        }
    }

    /// The front card's vm for this frame: built by `build` only when its
    /// revision moved, then shared by the height pass, the draw pass and the
    /// replacement's driver. `rev` is `None` when the revision is not known
    /// (the snapshot has changed since it was serialized): the vm is then
    /// built, and shared within the frame only.
    pub(crate) fn approval_frame_vm(
        &self,
        rev: Option<ApprovalVmRev>,
        build: impl FnOnce() -> Option<(serde_json::Value, u64)>,
    ) -> Option<Arc<(serde_json::Value, u64)>> {
        {
            let cache = self.approval_cards.lock().ok()?;
            if cache.in_frame
                && let Some(vm) = &cache.vm
            {
                return vm.clone();
            }
            if let Some(rev) = &rev
                && let Some((held, vm)) = &cache.by_rev
                && held == rev
            {
                return Some(vm.clone());
            }
        }
        let vm = build().map(Arc::new);
        let mut cache = self.approval_cards.lock().ok()?;
        cache.vm_builds += 1;
        if cache.in_frame {
            cache.vm = Some(vm.clone());
        }
        if let (Some(rev), Some(vm)) = (rev, &vm) {
            cache.by_rev = Some((rev, vm.clone()));
        }
        vm
    }

    /// How many times the approval vm was serialized and hashed since the
    /// host began.
    #[cfg(test)]
    pub(crate) fn approval_vm_builds(&self) -> u64 {
        self.approval_cards
            .lock()
            .map_or(0, |cache| cache.vm_builds)
    }

    /// How many times the card was drawn by Lua since the host began: a
    /// frame the cache answers does not count.
    #[cfg(test)]
    pub(crate) fn approval_card_renders(&self) -> u64 {
        self.approval_cards.lock().map_or(0, |cache| cache.renders)
    }

    fn approval_card_uncached(
        &self,
        vm_json: &serde_json::Value,
        width: u16,
    ) -> Option<CardContent> {
        let lua = &self.lua;
        let stats_key = "approval\u{0}builtin".to_string();
        if self
            .registries
            .surfaces
            .lock()
            .ok()?
            .unregistered_disabled(&stats_key)
        {
            return None;
        }
        let start = Instant::now();
        let drawn = builtin_module(lua).and_then(|module| {
            let Some((_module, builtin)) = module else {
                return Ok(None);
            };
            let vm = rb_lua::json::to_lua_plain(lua, vm_json).map_err(|error| error.to_string())?;
            let key = vm_json
                .get("tool")
                .and_then(|tool| tool.as_str())
                .unwrap_or("*");
            // The native card draws only when no replacement holds this
            // card (none installed, or one handed it back): the
            // replacement does not run in front of it.
            let drawn = crate::surface::without_replacement("approval", || {
                call_hook(
                    lua,
                    &self.registries,
                    "approval.render",
                    key,
                    vm,
                    Some(builtin),
                    width,
                )
            })
            .map_err(|error| error.to_string())?;
            // A module that is there and answers anything but a card of
            // the contract's shape — a raise the wrapper already caught, a
            // `false`, garbage — failed this draw: the fallback card is
            // what the user gets, and the failure counts toward the
            // module's three.
            card_from_lua(drawn)
                .map(Some)
                .ok_or_else(|| "the card module answered no card".to_string())
        });
        let us = u64::try_from(start.elapsed().as_micros()).unwrap_or(u64::MAX);
        let error = drawn.as_ref().err().cloned();
        let identity = hook_identity("approval", "render", &ClaimOwner::Host);
        self.approval_account(lua, &stats_key, &identity, us, error.as_deref());
        match drawn {
            // `Ok(None)` is a bare host with no module at all: nothing to
            // report, and the caller draws the fallback.
            Ok(Some(card)) => Some(card),
            Ok(None) | Err(_) => None,
        }
    }

    /// Whether a replacement of the approval surface may draw this frame:
    /// installed, not disabled by its failures, with its spec still parked.
    /// While one is, the native card draws nothing and the `approval`
    /// keymap mode stays off.
    pub fn approval_replaced(&self) -> bool {
        self.approval_replacement(&self.lua).is_some()
    }

    /// One frame of a replaced card: `show` on the frame the front card
    /// changed, `update` on every frame its vm did — the caller decides
    /// which. Nothing of the native card draws either way: the replacement
    /// owns the card.
    ///
    /// Returns whether the call failed (raised, or hit its deadline): a
    /// card nothing drew is the caller's to hand back to the native one.
    pub fn approval_replacement_show(
        &self,
        vm_json: &serde_json::Value,
        id: &str,
        rect: Rect,
    ) -> bool {
        self.approval_replacement_call("show", vm_json, id, rect)
    }

    /// See [`approval_replacement_show`](Self::approval_replacement_show).
    pub fn approval_replacement_update(
        &self,
        vm_json: &serde_json::Value,
        id: &str,
        rect: Rect,
    ) -> bool {
        self.approval_replacement_call("update", vm_json, id, rect)
    }

    /// The card closed: tell the replacement after its last frame, best
    /// effort. A `hide` that raises is reported; nothing else follows it.
    pub fn approval_replacement_hide(&self, id: &str) {
        let lua = &self.lua;
        let Some((stats_key, owner, spec)) = self.approval_replacement(lua) else {
            return;
        };
        let Ok(hide) = spec.get::<Option<Function>>("hide") else {
            return;
        };
        let Some(hide) = hide else {
            return;
        };
        let card = self.approval_card_handle(lua, id, Rect::default()).ok();
        let start = Instant::now();
        let ceiling = {
            let Ok(budget) = self.registries.budget.lock() else {
                return;
            };
            Duration::from_millis(budget.hook_card_ms)
        };
        let called =
            rb_lua::deadline::with_deadline(lua, start + ceiling, "render budget exceeded", || {
                hide.call::<Value>(card)
            });
        let error = called.err().map(|error| error.to_string());
        let us = u64::try_from(start.elapsed().as_micros()).unwrap_or(u64::MAX);
        let identity = hook_identity("approval", "*", &owner);
        self.approval_account(lua, &stats_key, &identity, us, error.as_deref());
    }

    /// One `show`/`update` call of a replaced card, with its handle. True
    /// when the call raised or hit its deadline.
    fn approval_replacement_call(
        &self,
        which: &'static str,
        vm_json: &serde_json::Value,
        id: &str,
        rect: Rect,
    ) -> bool {
        let lua = &self.lua;
        let Some((stats_key, owner, spec)) = self.approval_replacement(lua) else {
            return false;
        };
        let function: Option<Function> = if which == "show" {
            spec.get("show").ok()
        } else {
            match spec.get::<Option<Function>>("update").ok() {
                Some(Some(update)) => Some(update),
                _ => spec.get("show").ok(),
            }
        };
        let Some(function) = function else {
            return false;
        };
        let vm = match rb_lua::json::to_lua_plain(lua, vm_json) {
            Ok(vm) => vm,
            Err(_) => return false,
        };
        let Ok(card) = self.approval_card_handle(lua, id, rect) else {
            return false;
        };
        let start = Instant::now();
        let ceiling = {
            let Ok(budget) = self.registries.budget.lock() else {
                return false;
            };
            Duration::from_millis(budget.hook_card_ms)
        };
        let called =
            rb_lua::deadline::with_deadline(lua, start + ceiling, "render budget exceeded", || {
                function.call::<Value>((vm, card))
            });
        // A replacement may answer `false` to draw nothing this frame;
        // anything else it returns is its own to keep.
        let error = called.err().map(|error| error.to_string());
        let us = u64::try_from(start.elapsed().as_micros()).unwrap_or(u64::MAX);
        let identity = hook_identity("approval", "*", &owner);
        self.approval_account(lua, &stats_key, &identity, us, error.as_deref());
        error.is_some()
    }

    /// The replacement as it may run: its accounting key, its owner (what
    /// its notices name) and its parked spec. `None` when nothing replaces
    /// the surface, it is disabled for this build, or its spec is gone.
    fn approval_replacement(&self, lua: &Lua) -> Option<(String, ClaimOwner, Table)> {
        let surfaces = self.registries.surfaces.lock().ok()?;
        let held = surfaces.replacement("approval")?.clone();
        let key = format!("approval\u{0}{}", held.owner.key());
        if surfaces.unregistered_disabled(&key) {
            return None;
        }
        let spec = lua.registry_value::<Table>(&held.spec).ok()?;
        Some((key, held.owner.clone(), spec))
    }

    /// The `card` handle of one replaced frame: `win` (the rect the
    /// native card would occupy), `answer` (`rb.ui.approval.answer` bound
    /// to this card's id) and `close` (hand this card back to the native
    /// one). Stale ids answer nothing: the send rebuilds the decision
    /// against the card that is live by then.
    fn approval_card_handle(&self, lua: &Lua, id: &str, rect: Rect) -> mlua::Result<Table> {
        let card = lua.create_table()?;
        card.set("id", id)?;
        let win = lua.create_table()?;
        win.set("x", rect.x)?;
        win.set("y", rect.y)?;
        win.set("width", rect.width)?;
        win.set("height", rect.height)?;
        card.set("win", win)?;
        let regs = self.registries.clone();
        let answer_id = id.to_string();
        let answer =
            lua.create_function(
                move |_, decision: Table| match super::api::approval::push_answer(
                    &regs, &answer_id, &decision,
                ) {
                    Ok(()) => Ok((Some(true), None)),
                    Err(message) => Ok((None, Some(message))),
                },
            )?;
        card.set("answer", answer)?;
        let effects = self.registries.effects.clone();
        let close_id = id.to_string();
        let close = lua.create_function(move |_, ()| {
            effects.push(UiEffect::ApprovalCardClose {
                id: close_id.clone(),
            });
            Ok(())
        })?;
        card.set("close", close)?;
        Ok(card)
    }

    /// Time one finished call of the card or the replacement, report what
    /// the accounting wants said out loud, and let three failures in a row
    /// disable it. The identity is the wrapper's own for a replacement:
    /// the surface's name with its owner.
    fn approval_account(
        &self,
        lua: &Lua,
        stats_key: &str,
        identity: &str,
        us: u64,
        error: Option<&str>,
    ) {
        let mut disabled_now = false;
        let notices = {
            let Ok(mut surfaces) = self.registries.surfaces.lock() else {
                return;
            };
            let was_disabled = surfaces.unregistered_disabled(stats_key);
            let live = rb_lua::config::LiveOptions::of(lua);
            let patch_gen = live.as_ref().map_or(0, |live| live.patch_generation());
            let (_, card_us) = surfaces.soft_budgets(live.as_ref(), patch_gen);
            let notices = surfaces.record_unregistered(
                stats_key,
                identity,
                FinishedCall {
                    us,
                    budget_us: card_us,
                    error,
                },
                Instant::now(),
            );
            if !was_disabled && surfaces.unregistered_disabled(stats_key) {
                disabled_now = true;
            }
            notices
        };
        for notice in &notices {
            self.approval_notice(notice);
        }
        // The third failure in a row ends the card (or its replacement) for
        // the build: the user is told why the card they see is another one.
        if disabled_now {
            let (who, instead) = if stats_key.ends_with("builtin") {
                ("the shipped approval card", "The minimal card")
            } else {
                ("the approval replacement", "The shipped card")
            };
            let last = error.map_or(String::new(), |error| format!(" (last: {error})"));
            self.approval_notice(&crate::surface::CallNotice {
                error: true,
                message: format!(
                    "E: {who} failed three times in a row{last}. {instead} is used for the rest of this session."
                ),
            });
        }
    }

    /// One accounting notice out loud, as the wrapper delivers its own: a
    /// diagnostic for an error, and a toast either way.
    fn approval_notice(&self, notice: &crate::surface::CallNotice) {
        if notice.error
            && let Ok(mut diagnostics) = self.registries.diagnostics.lock()
        {
            diagnostics.push(crate::diagnostics::UiDiagnostic {
                kind: crate::diagnostics::UiDiagnosticKind::CallbackError,
                severity: crate::diagnostics::UiDiagnosticSeverity::Error,
                message: notice.message.clone(),
                source: Some("ui.hook".to_string()),
                registry_id: None,
            });
        }
        self.registries
            .effects
            .push(UiEffect::Notify(crate::lua::Toast {
                text: notice.message.clone(),
                level: if notice.error {
                    crate::lua::ToastLevel::Error
                } else {
                    crate::lua::ToastLevel::Warn
                },
                timeout_ms: None,
                desktop: false,
                source: "ui.hook".to_string(),
            }));
    }
}
