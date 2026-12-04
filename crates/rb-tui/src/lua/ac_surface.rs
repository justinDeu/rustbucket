//! The `autocomplete` surface's driver: the popup's Lua side. The runtime's
//! draw path asks with plain data and draws what comes back — the rows the
//! `autocomplete.row` hooks drew, or the float a replacement drew — and the
//! built-in rows are built in Rust when neither stands, so a popup nobody
//! touched draws without a line of Lua.
//!
//! The row hooks go through the wrapper ([`crate::surface::call_hook`]): its
//! cache holds one row per distinct item per open, because the vm's hash
//! (`v`, value, kind…) is the cache key. The replacement is called
//! directly, not through a chain: `show`, `update` and `hide` are the
//! popup's own lifecycle, and the wrapper knows no hook whose chain is the
//! replacement alone. It runs under the card class's wall-clock ceiling
//! with the same accounting the wrapper keeps: timed against the soft
//! budget, errors reported under the surface's name, three in a row disable
//! it for the rest of the build.

use super::*;
use crate::surface::{FinishedCall, call_hook, hook_identity};
use mlua::Function;
use std::time::Duration;

/// One styled run of one column: `text` in the highlight group `hl` (a full
/// name such as `ui.autocomplete.description`), or in the column's own.
#[derive(Clone, Debug)]
pub struct AcSpan {
    pub text: String,
    pub hl: Option<String>,
}

/// One row's columns as the surface drew them — the same shape the built-in
/// builds, so the layout does not care who drew. `hidden` is the `false` a
/// hook returns to draw no row at all.
#[derive(Clone, Debug, Default)]
pub struct AcRow {
    pub hidden: bool,
    pub icon: Option<Vec<AcSpan>>,
    pub name: Vec<AcSpan>,
    pub hint: Option<Vec<AcSpan>>,
    pub description: Option<Vec<AcSpan>>,
    pub kind: Option<Vec<AcSpan>>,
}

/// One item, as the row hooks and a replacement see it.
pub struct AcItemData<'a> {
    pub value: &'a str,
    pub description: &'a str,
    pub hint: Option<&'a str>,
    pub kind: &'a str,
    /// Where the item came from: the command registry's own source string
    /// (`skill`, `daemon`, `lua`), or the argument completion's source name.
    pub source: &'a str,
}

/// The rows of one popup: the items the window will draw, the open
/// revision (every vm's `v`) and the popup's inner width (every ctx's
/// `width`).
pub struct AcRowsCall<'a> {
    pub items: &'a [AcItemData<'a>],
    pub rev: u64,
    pub width: u16,
}

/// What a replaced popup drew for one frame.
pub enum AcPopupDraw {
    /// A node to draw in the popup's float.
    Node(Box<RenderNode>),
    /// `false`: no popup at all this frame.
    Nothing,
}

/// One frame of a replaced popup. `opening` picks `show` over `update`.
pub struct AcPopupCall<'a> {
    pub rev: u64,
    /// Every item, not only the window: a replacement scrolls its own.
    pub items: &'a [AcItemData<'a>],
    /// The selected row, counted from zero over all items.
    pub selected: usize,
    pub query: &'a str,
    /// The input box's top-left, the popup's anchor.
    pub anchor: (u16, u16),
    /// The popup's inner width, the ctx's `width`.
    pub width: u16,
    /// The frame the popup opened on: call `show`, else `update`.
    pub opening: bool,
}

/// The built-in row of one item: plain runs in the surface's groups. The
/// match highlighting and the selection are overlays the layout stacks in
/// Rust, on the built-in's rows and the hooks' alike.
pub fn ac_builtin_row(options: &AutocompleteOptions, item: &AcItemData<'_>) -> AcRow {
    let mut row = AcRow {
        icon: Some(vec![AcSpan {
            text: options.icon(item.kind).to_string(),
            hl: Some("ui.autocomplete.icon".into()),
        }]),
        name: vec![AcSpan {
            text: item.value.to_string(),
            hl: None,
        }],
        ..AcRow::default()
    };
    if let Some(hint) = item.hint.filter(|hint| !hint.is_empty()) {
        row.hint = Some(vec![AcSpan {
            text: hint.to_string(),
            // No group of its own: the layout styles a hint with the
            // description styles, selected or not.
            hl: None,
        }]);
    }
    if !item.description.is_empty() {
        row.description = Some(vec![AcSpan {
            text: item.description.to_string(),
            hl: None,
        }]);
    }
    row.kind = Some(vec![AcSpan {
        text: options.kind_label(item.kind).to_string(),
        hl: Some(format!("ui.autocomplete.kind.{}", item.kind)),
    }]);
    row
}

/// The most runs one column may hold, and the most bytes of text, from
/// whatever a hook returned: a row is one line of a popup.
const MAX_RUNS: usize = 64;
const MAX_RUN_BYTES: usize = 4096;

/// The vm of one item, the same table for the row hooks and a replacement.
fn item_vm(lua: &Lua, item: &AcItemData<'_>, icon: &str, rev: u64) -> mlua::Result<Table> {
    let vm = lua.create_table()?;
    vm.set("v", rev)?;
    vm.set("value", item.value)?;
    vm.set("description", item.description)?;
    match item.hint {
        Some(hint) => vm.set("hint", hint)?,
        None => vm.set("hint", Value::Nil)?,
    }
    vm.set("kind", item.kind)?;
    vm.set("source", item.source)?;
    vm.set("icon", icon)?;
    Ok(vm)
}

/// A row as the hooks return it and the built-in hands them through
/// `ctx.default`: a table keyed by column — `icon`, `name`, `hint`,
/// `description`, `kind` — each a string or a list of `{ text, hl }` runs.
fn row_to_lua(lua: &Lua, row: &AcRow) -> mlua::Result<Value> {
    if row.hidden {
        return Ok(Value::Boolean(false));
    }
    let runs = |lua: &Lua, spans: &[AcSpan]| -> mlua::Result<Value> {
        let list = lua.create_table()?;
        for (at, span) in spans.iter().enumerate() {
            let run = lua.create_table()?;
            run.set("text", span.text.as_str())?;
            match &span.hl {
                Some(hl) => run.set("hl", hl.as_str())?,
                None => run.set("hl", Value::Nil)?,
            }
            list.set((at + 1) as i64, run)?;
        }
        Ok(Value::Table(list))
    };
    let out = lua.create_table()?;
    out.set("name", runs(lua, &row.name)?)?;
    if let Some(spans) = &row.icon {
        out.set("icon", runs(lua, spans)?)?;
    }
    if let Some(spans) = &row.hint {
        out.set("hint", runs(lua, spans)?)?;
    }
    if let Some(spans) = &row.description {
        out.set("description", runs(lua, spans)?)?;
    }
    if let Some(spans) = &row.kind {
        out.set("kind", runs(lua, spans)?)?;
    }
    Ok(Value::Table(out))
}

/// The spans of one column as a hook drew it: a string is one plain run, a
/// table a list of `{ text, hl }` runs. `None` leaves the column out.
fn spans_from_lua(value: Value) -> mlua::Result<Option<Vec<AcSpan>>> {
    let mut spans = Vec::new();
    match value {
        Value::Nil => return Ok(None),
        Value::String(text) => spans.push(AcSpan {
            text: text.to_str()?.to_string(),
            hl: None,
        }),
        Value::Table(list) => {
            let mut bytes = 0;
            for slot in 1..=MAX_RUNS {
                let run: Value = match list.raw_get(slot) {
                    Ok(Value::Nil) | Err(_) => break,
                    Ok(run) => run,
                };
                let span = match run {
                    Value::String(text) => AcSpan {
                        text: text.to_str()?.to_string(),
                        hl: None,
                    },
                    Value::Table(run) => {
                        let text: Value = run.get("text")?;
                        let Value::String(text) = text else {
                            continue;
                        };
                        AcSpan {
                            text: text.to_str()?.to_string(),
                            hl: run.get::<Option<String>>("hl")?.filter(|hl| !hl.is_empty()),
                        }
                    }
                    _ => continue,
                };
                bytes += span.text.len();
                if bytes > MAX_RUN_BYTES {
                    break;
                }
                spans.push(span);
            }
        }
        _ => return Ok(None),
    }
    Ok(Some(spans))
}

/// One hook's answer as a row. `None` is whatever the contract does not
/// name: the caller draws the built-in row rather than nothing.
fn row_from_lua(drawn: Value) -> Option<AcRow> {
    match drawn {
        Value::Boolean(false) => Some(AcRow {
            hidden: true,
            ..AcRow::default()
        }),
        Value::Table(table) => {
            let mut row = AcRow::default();
            for column in ["icon", "name", "hint", "description", "kind"] {
                let value: Value = table.get(column).ok()?;
                let Some(spans) = spans_from_lua(value).ok()? else {
                    continue;
                };
                match column {
                    "icon" => row.icon = Some(spans),
                    "name" => row.name = spans,
                    "hint" => row.hint = Some(spans),
                    "description" => row.description = Some(spans),
                    "kind" => row.kind = Some(spans),
                    _ => {}
                }
            }
            Some(row)
        }
        _ => None,
    }
}

impl UiLuaHost {
    /// Whether any `autocomplete.row` hook would run. A replacement in place
    /// answers `false`: the hooks of a replaced surface do not run, and a
    /// replacement that declines draws the built-in, not the hooks it
    /// replaced. One probe per hook generation — the answer cannot change
    /// until the generation does.
    pub fn ac_rows_live(&self) -> bool {
        let Ok(surfaces) = self.registries.surfaces.lock() else {
            return false;
        };
        if surfaces.replacement("autocomplete").is_some() {
            return false;
        }
        let generation = surfaces.generation();
        let mut probe = self.ac_probe.lock().unwrap_or_else(|e| e.into_inner());
        if probe.0 != generation {
            // `hook_rows` walks every hook of every surface; the answer
            // holds until the generation moves again.
            let live = surfaces
                .hook_rows()
                .iter()
                .any(|row| row.name == "autocomplete.row" && !row.disabled);
            *probe = (generation, live);
        }
        probe.1
    }

    /// The rows of one popup: each item of the window through
    /// `autocomplete.row`, with the built-in row as the chain's floor and as
    /// the `ctx.default` a hook calls. `None` when the calls themselves
    /// failed — the caller draws the built-in rows in Rust. A hook that
    /// raised, or returned nothing the contract names, has already drawn
    /// through the wrapper's own fallback.
    pub fn ac_rows(&self, call: &AcRowsCall<'_>) -> Option<Vec<AcRow>> {
        let lua = &self.lua;
        let options = self.registries.options.lock().ok()?.autocomplete.clone();
        let mut out = Vec::with_capacity(call.items.len());
        for item in call.items {
            let icon = options.icon(item.kind).to_string();
            let vm = item_vm(lua, item, &icon, call.rev).ok()?;
            let builtin_row = ac_builtin_row(&options, item);
            let builtin = lua
                .create_function({
                    // The row is data for the closure to hand back; it never
                    // changes, so a clone parks it there for the call.
                    let row = builtin_row.clone();
                    move |lua, (_vm, _ctx): (Value, Value)| row_to_lua(lua, &row)
                })
                .ok()?;
            let drawn = call_hook(
                lua,
                &self.registries,
                "autocomplete.row",
                item.kind,
                Value::Table(vm),
                Some(builtin),
                call.width,
            )
            .ok()?;
            out.push(row_from_lua(drawn).unwrap_or(builtin_row));
        }
        Some(out)
    }

    /// Whether a replacement of the autocomplete surface may draw this
    /// frame: installed, not disabled by its failures, with its spec still
    /// parked.
    pub fn ac_replaced(&self) -> bool {
        self.ac_replacement(&self.lua).is_some()
    }

    /// One frame of a replaced popup: `show` on the frame it opened,
    /// `update` on every frame after — or `show` again when the spec
    /// declares no `update`. `None` means nothing of the replacement drew,
    /// whatever went wrong already reported: the caller draws the rows.
    pub fn ac_popup(&self, call: &AcPopupCall<'_>) -> Option<AcPopupDraw> {
        let lua = &self.lua;
        let (stats_key, owner, spec) = self.ac_replacement(lua)?;
        let function: Function = if call.opening {
            spec.get("show").ok()?
        } else {
            match spec.get::<Option<Function>>("update").ok()? {
                Some(update) => update,
                None => spec.get("show").ok()?,
            }
        };
        let options = self.registries.options.lock().ok()?.autocomplete.clone();
        // The vm: the whole popup, not one row — the replacement scrolls,
        // highlights and lays out on its own.
        let vm = lua.create_table().ok()?;
        vm.set("v", call.rev).ok()?;
        vm.set("selected", call.selected + 1).ok()?;
        vm.set("query", call.query).ok()?;
        let anchor = lua.create_table().ok()?;
        anchor.set("x", call.anchor.0).ok()?;
        anchor.set("y", call.anchor.1).ok()?;
        vm.set("anchor", anchor).ok()?;
        let items = lua.create_table().ok()?;
        for (at, item) in call.items.iter().enumerate() {
            let one = item_vm(lua, item, options.icon(item.kind), call.rev).ok()?;
            items.set((at + 1) as i64, one).ok()?;
        }
        vm.set("items", items).ok()?;
        let ctx = self.ac_ctx(lua, call.width).ok()?;
        let start = Instant::now();
        let ceiling = {
            let budget = self.registries.budget.lock().ok()?;
            Duration::from_millis(budget.hook_card_ms)
        };
        let called =
            rb_lua::deadline::with_deadline(lua, start + ceiling, "render budget exceeded", || {
                function.call::<Value>((Value::Table(vm), Value::Table(ctx)))
            });
        // A node, `false` for no popup at all — anything else, a raise or a
        // value that is not a node, is the call's own failure.
        if let Ok(Value::Table(node)) = &called {
            // The replacement's own paint, named for `/inspect`.
            let src = crate::surface::hook_identity("autocomplete", "*", &owner);
            let _ = node.raw_set("src", src);
        }
        let drawn: Result<AcPopupDraw, String> = match &called {
            Ok(Value::Boolean(false)) => Ok(AcPopupDraw::Nothing),
            Ok(value) => crate::lua::render_node_from_lua_value(value.clone())
                .map(|node| AcPopupDraw::Node(Box::new(node)))
                .map_err(|error| error.to_string()),
            Err(error) => Err(error.to_string()),
        };
        let error = drawn.as_ref().err().cloned();
        let us = u64::try_from(start.elapsed().as_micros()).unwrap_or(u64::MAX);
        self.ac_account(lua, &stats_key, &owner, us, error.as_deref());
        drawn.ok()
    }

    /// The popup closed: tell the replacement after its last frame, best
    /// effort. A `hide` that raises is reported; nothing else follows it.
    pub fn ac_popup_hide(&self) {
        let lua = &self.lua;
        let Some((stats_key, owner, spec)) = self.ac_replacement(lua) else {
            return;
        };
        let Ok(hide) = spec.get::<Option<Function>>("hide") else {
            return;
        };
        let Some(hide) = hide else {
            return;
        };
        let start = Instant::now();
        let ceiling = {
            let Ok(budget) = self.registries.budget.lock() else {
                return;
            };
            Duration::from_millis(budget.hook_card_ms)
        };
        let called =
            rb_lua::deadline::with_deadline(lua, start + ceiling, "render budget exceeded", || {
                hide.call::<Value>(())
            });
        let error = called.err().map(|error| error.to_string());
        let us = u64::try_from(start.elapsed().as_micros()).unwrap_or(u64::MAX);
        self.ac_account(lua, &stats_key, &owner, us, error.as_deref());
    }

    /// The replacement as it may run: its accounting key, its owner (what
    /// its notices name) and its parked spec. `None` when nothing replaces
    /// the surface, it is disabled for this build, or its spec is gone.
    fn ac_replacement(&self, lua: &Lua) -> Option<(String, ClaimOwner, Table)> {
        let surfaces = self.registries.surfaces.lock().ok()?;
        let held = surfaces.replacement("autocomplete")?.clone();
        let key = format!("autocomplete\u{0}{}", held.owner.key());
        if surfaces.unregistered_disabled(&key) {
            return None;
        }
        let spec = lua.registry_value::<Table>(&held.spec).ok()?;
        Some((key, held.owner, spec))
    }

    /// The ctx of a direct replacement call, the same fields a hook's ctx
    /// holds: `width`, `key`, `hook` and the surface's `opts`.
    fn ac_ctx(&self, lua: &Lua, width: u16) -> mlua::Result<Table> {
        let ctx = lua.create_table()?;
        ctx.set("width", width)?;
        ctx.set("key", "*")?;
        ctx.set("hook", "autocomplete")?;
        ctx.set("opts", self.ac_opts(lua)?)?;
        Ok(ctx)
    }

    /// The surface's options as the wrapper hands them to a hook: a copy of
    /// the parked base, function markers resolved, so writing to `ctx.opts`
    /// changes no other call.
    fn ac_opts(&self, lua: &Lua) -> mlua::Result<Table> {
        let live = rb_lua::config::LiveOptions::of(lua);
        let patch_gen = live.as_ref().map_or(0, |live| live.patch_generation());
        let build = || {
            // The wrapper's own `opts_table` is private; this is its reading
            // for a surface whose definition declares no defaults — the
            // options file owns them, so the effective table is all of it.
            let out = lua.create_table()?;
            if let Some(serde_json::Value::Object(map)) = live
                .as_ref()
                .and_then(|live| live.option("ui.autocomplete"))
            {
                for (key, value) in map {
                    let converted = if let Some(function) = value
                        .as_str()
                        .and_then(|marker| rb_lua::config::take_function(lua, marker))
                    {
                        Value::Function(function)
                    } else {
                        rb_lua::json::to_lua_plain(lua, &value)?
                    };
                    out.raw_set(key.as_str(), converted)?;
                }
            }
            Ok(out)
        };
        self.registries
            .surfaces
            .lock()
            .map_err(|_| mlua::Error::RuntimeError("a registry lock is poisoned".into()))?
            .opts_copy(lua, "autocomplete", patch_gen, build)
    }

    /// Time one finished call of the replacement, report what the accounting
    /// wants said out loud, and let its three-in-a-row failures disable it.
    /// The identity is the wrapper's own for a replacement: the surface's
    /// name with its owner.
    fn ac_account(
        &self,
        lua: &Lua,
        stats_key: &str,
        owner: &ClaimOwner,
        us: u64,
        error: Option<&str>,
    ) {
        let identity = hook_identity("autocomplete", "*", owner);
        let notices = {
            let Ok(mut surfaces) = self.registries.surfaces.lock() else {
                return;
            };
            let live = rb_lua::config::LiveOptions::of(lua);
            let patch_gen = live.as_ref().map_or(0, |live| live.patch_generation());
            let (_, card_us) = surfaces.soft_budgets(live.as_ref(), patch_gen);
            surfaces.record_unregistered(
                stats_key,
                &identity,
                FinishedCall {
                    us,
                    budget_us: card_us,
                    error,
                },
                Instant::now(),
            )
        };
        for notice in &notices {
            self.ac_notice(notice);
        }
    }

    /// One accounting notice out loud, as the wrapper delivers its own: a
    /// diagnostic for an error, and a toast either way.
    fn ac_notice(&self, notice: &crate::surface::CallNotice) {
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
                timeout_ms: crate::lua::DEFAULT_TOAST_MS,
                desktop: false,
                source: "ui.hook".to_string(),
            }));
    }
}
