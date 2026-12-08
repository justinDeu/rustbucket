//! The `rb.ui` table: its registration and the state, viewport and
//! theme namespaces.

use super::*;

mod action;
mod agents;
pub(in crate::lua) mod approval;
mod completion;
mod effects;
mod events;
mod field;
mod focus;
mod live;
mod overlay;
mod question;
mod spec;
mod statusline;
mod timer;
mod win;

pub use agents::{MentionSources, SubmitHooks, SubmitOutcome};
pub use approval::AnswerSpec;
pub(crate) use approval::build_decision;
pub use completion::{BUILT_IN_SOURCES, CompletionSources};
pub use effects::{
    ClipboardCopy, DEFAULT_TOAST_MS, EffectQueue, InputMirror, IpcClaim, Toast, ToastLevel,
    UiEffect, UrlOpener,
};
pub use events::{EventHandlers, HandlerError, UI_EVENTS, variant_name};
pub use live::LiveTree;
pub use overlay::{
    MAX_OVERLAYS, PickerAlign, PickerColumn, PickerItem, PickerItems, PickerPlacement,
    PickerPresentation, PickerRender, PickerSpec, RowCache,
};
pub use timer::{MAX_TIMERS, Timer, TimerTable};
pub use win::{
    FocusTop, MAX_WINDOWS, RedrawMode, WinBackdrop, WinCall, WinCallbacks, WinCtxArgs, WinFooter,
    WinFrame, WinKey, WinKeyAction, WinMouseEvent, WinMouseKind, WinSpec, WinStyleNames, WinTable,
};
mod plugin_state;
mod request;

pub use plugin_state::PluginState;
pub use request::{Answer, Outgoing, PluginRequests};

pub(super) fn register_rb_ui_api(lua: &Lua, registries: &UiRegistries) -> mlua::Result<()> {
    let rb = rb_lua::rb_table(lua)?;
    let ui = lua.create_table()?;

    register_state_namespace(lua, &ui, registries)?;
    register_viewport_namespace(lua, &ui)?;
    text_api::register(lua, &ui)?;
    register::register_layout_namespace(lua, &ui, registries)?;
    register::register_panel_namespace(lua, &ui, registries)?;
    register::register_statusline_namespace(lua, &ui, registries)?;
    statusline::register(lua, &ui, registries)?;
    register::register_renderer_namespace(lua, &ui, registries)?;
    register::register_hook_namespace(lua, &ui, registries)?;
    register::register_replace_namespace(lua, &ui, registries)?;
    register::register_surface_namespace(lua, &ui, registries)?;
    // The shipped surfaces, before anything the user wrote can hook them.
    register::define_builtin_surfaces(lua, registries)?;
    register::register_keymap_namespace(lua, &ui, registries)?;
    register::register_command_namespace(lua, &ui, registries)?;
    register_theme_namespace(lua, &ui, registries)?;
    register_hl_namespace(lua, &ui, registries)?;
    register::register_input_namespace(lua, &ui, registries)?;
    register::register_mouse_namespace(lua, &ui, registries)?;
    register_tool_label(lua, &ui, registries)?;
    effects::register(lua, &ui, registries)?;
    focus::register(lua, &ui, registries)?;
    timer::register(lua, &ui, registries)?;
    win::register(lua, &ui, registries)?;
    field::register(lua, &ui, registries)?;
    agents::register(lua, &ui, registries)?;
    approval::register(lua, &ui, registries)?;
    overlay::register(lua, &ui, registries)?;
    completion::register(lua, &ui, registries)?;
    action::register(lua, &ui, registries)?;
    events::register(lua, &ui, registries)?;
    plugin_state::register(lua, &ui, registries)?;
    request::register(lua, &ui, registries)?;
    question::register(lua, &ui, registries)?;

    rb.set("ui", ui)?;

    // rb.dictation.* — top-level (not under rb.ui), mirroring how providers are
    // exposed. Config-as-code: setup{}, runtime toggles, doctor.
    register::register_dictation_namespace(lua, &rb, registries)?;

    Ok(())
}

// ---------------------------------------------------------------------------
// rb.ui.tool_label
// ---------------------------------------------------------------------------

/// `rb.ui.tool_label(name)` and `rb.ui.tool_label.set(name, label)`: a table
/// that can be called, over the registry's label table. A tool the table does
/// not name gets a fallback label, so a plugin's tool needs no entry.
fn register_tool_label(lua: &Lua, ui: &Table, registries: &UiRegistries) -> mlua::Result<()> {
    let table = lua.create_table()?;
    rb_lua::doc::bind(
        lua,
        &table,
        rb_lua::doc::FnDoc::sig(
            "rb.ui.tool_label.set",
            "fun(name: string, label: string)",
            "Name how a tool shows in the transcript and the approval card.",
        )
        .phase(rb_lua::doc::Phase::Reg),
        {
            let registries = registries.clone();
            move |_, (name, label): (String, String)| {
                registries
                    .tool_labels
                    .lock()
                    .map_err(lock_err)?
                    .insert(name, label);
                Ok(())
            }
        },
    )?;
    let meta = lua.create_table()?;
    let registries = registries.clone();
    meta.set(
        "__call",
        lua.create_function(move |_, (_, name): (Value, Value)| {
            let name = match name {
                Value::String(name) => name.to_str()?.to_string(),
                _ => String::new(),
            };
            Ok(registries.tool_label(&name))
        })?,
    )?;
    table.set_metatable(Some(meta))?;
    ui.set("tool_label", table)
}

// ---------------------------------------------------------------------------
// rb.ui.state
// ---------------------------------------------------------------------------

pub(super) fn register_state_namespace(
    lua: &Lua,
    ui: &Table,
    registries: &UiRegistries,
) -> mlua::Result<()> {
    let state_tbl = lua.create_table()?;

    {
        let panel_state = registries.panel_state.clone();
        let item_maps = registries.item_maps.clone();
        let f = lua.create_function(move |_, (panel_id, value): (String, Value)| {
            let json = lua_value_to_json_serde(value).map_err(rt_err)?;
            let mut states = panel_state.lock().map_err(lock_err)?;
            let mut slots = item_maps.lock().map_err(lock_err)?;
            // False only when an `item_map_tail` found no list to extend.
            Ok(super::item_map::store_panel(
                &mut states,
                &mut slots,
                panel_id,
                json,
            ))
        })?;
        state_tbl.set("set_panel", f)?;
    }

    {
        let panel_state = registries.panel_state.clone();
        let item_maps = registries.item_maps.clone();
        let f = lua.create_function(move |lua, panel_id: String| {
            let states = panel_state.lock().map_err(lock_err)?;
            let slots = item_maps.lock().map_err(lock_err)?;
            let value = super::item_map::merged_panel(&states, &slots, &panel_id)
                .unwrap_or(serde_json::Value::Null);
            drop((states, slots));
            json_to_lua_value(lua, &value)
        })?;
        state_tbl.set("get_panel", f)?;
    }

    {
        let panel_state = registries.panel_state.clone();
        let item_maps = registries.item_maps.clone();
        let f = lua.create_function(move |_, panel_id: String| {
            let mut states = panel_state.lock().map_err(lock_err)?;
            item_maps.lock().map_err(lock_err)?.remove(&panel_id);
            states.remove(&panel_id);
            Ok(())
        })?;
        state_tbl.set("clear_panel", f)?;
    }

    ui.set("state", state_tbl)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// rb.ui.viewport
// ---------------------------------------------------------------------------

fn register_viewport_namespace(lua: &Lua, ui: &Table) -> mlua::Result<()> {
    let viewport_tbl = lua.create_table()?;

    {
        let f = lua.create_function(
            move |lua,
                  (item_count, item_height, viewport_height, scroll_offset): (
                usize,
                u32,
                u32,
                u32,
            )| {
                let result = crate::viewport::fixed_height_window(
                    item_count,
                    item_height,
                    viewport_height,
                    scroll_offset,
                );
                let value = serde_json::to_value(result)
                    .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                json_to_lua_value(lua, &value)
            },
        )?;
        viewport_tbl.set("fixed_height", f)?;
    }

    {
        let f = lua.create_function(
            move |lua, (item_heights, viewport_height, scroll_offset): (Vec<u32>, u32, u32)| {
                let result = crate::viewport::variable_height_window(
                    &item_heights,
                    viewport_height,
                    scroll_offset,
                );
                let value = serde_json::to_value(result)
                    .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                json_to_lua_value(lua, &value)
            },
        )?;
        viewport_tbl.set("variable_height", f)?;
    }

    {
        let f = lua.create_function(
            move |_lua, (scroll_offset, prev_total, new_total): (u32, u32, u32)| {
                Ok(crate::viewport::growth_compensated_offset(
                    scroll_offset,
                    prev_total,
                    new_total,
                ))
            },
        )?;
        viewport_tbl.set("compensate_growth", f)?;
    }

    ui.set("viewport", viewport_tbl)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// rb.ui.theme
// ---------------------------------------------------------------------------

/// A theme that says `extends = "<id>"` starts from that theme's palette and
/// styles, and its own entries win. The parent is read when the child
/// registers, so a later change to the parent does not reach the child.
/// Load the file of the parent theme a spec extends when nothing registered it
/// yet, as `set_theme` does for a theme it is asked for. A theme the user's
/// `init.lua` registers comes before the plugins that ship the bundled ones.
fn load_parent(lua: &Lua, reg: &Arc<Mutex<ThemeRegistry>>, spec: &Table) -> mlua::Result<()> {
    let Some(parent) = spec.get::<Option<String>>("extends")? else {
        return Ok(());
    };
    if reg
        .lock()
        .map_err(lock_err)?
        .canonical_id(&parent)
        .is_some()
    {
        return Ok(());
    }
    let module = format!("rb.ui.themes.{}", parent.replace('-', "_"));
    if parent.contains('.') || !rb_lua::runtime_path::has_module(lua, &module)? {
        return Ok(());
    }
    lua.globals()
        .get::<mlua::Function>("require")?
        .call::<Value>(module)?;
    Ok(())
}

/// Merge the parent of `extends` into `theme`, then settle it: palette
/// references resolve, `bg` and `fg` must exist, every style color must name
/// something (`UiTheme::finish`).
fn inherit(reg: &ThemeRegistry, spec: &Table, theme: &mut UiTheme) -> mlua::Result<()> {
    if let Some(parent) = spec.get::<Option<String>>("extends")? {
        let Some(parent) = reg.canonical_id(&parent).and_then(|id| reg.get(&id)) else {
            return Err(mlua::Error::RuntimeError(format!(
                "theme '{}' extends '{parent}', which is not registered",
                theme.id
            )));
        };
        // The parent's palette as written, so a child that overrides a key
        // that another entry names takes that entry along.
        let mut palette = if parent.raw_palette.is_empty() {
            parent.palette.clone()
        } else {
            parent.raw_palette.clone()
        };
        // Palette keys match without regard to case, so the child's key
        // replaces the parent's whatever its case.
        palette.retain(|key, _| {
            !theme
                .palette
                .keys()
                .any(|own| own.eq_ignore_ascii_case(key))
        });
        palette.append(&mut theme.palette);
        theme.palette = palette;
        let mut styles = parent.styles.clone();
        styles.append(&mut theme.styles);
        theme.styles = styles;
        let mut links = parent.links.clone();
        links.append(&mut theme.links);
        theme.links = links;
    }
    theme.finish().map_err(mlua::Error::RuntimeError)
}

pub(super) fn register_theme_namespace(
    lua: &Lua,
    ui: &Table,
    registries: &UiRegistries,
) -> mlua::Result<()> {
    let theme_tbl = lua.create_table()?;

    // rb.ui.theme.register(id, spec)
    {
        let reg = registries.themes.clone();
        let regs = registries.clone();
        let f = lua.create_function(move |lua, (id, tbl): (String, Table)| {
            let mut theme = lua_table_to_theme(&id, &tbl).map_err(rt_err)?;
            load_parent(lua, &reg, &tbl)?;
            regs.claimed(lua, "theme", &id, "theme", false, || {
                let mut reg = reg.lock().map_err(lock_err)?;
                inherit(&reg, &tbl, &mut theme)?;
                reg.replace(theme);
                Ok(())
            })
        })?;
        theme_tbl.set("register", f)?;
    }

    // rb.ui.theme.replace(id, spec)
    {
        let reg = registries.themes.clone();
        let regs = registries.clone();
        let f = lua.create_function(move |lua, (id, tbl): (String, Table)| {
            let mut theme = lua_table_to_theme(&id, &tbl).map_err(rt_err)?;
            load_parent(lua, &reg, &tbl)?;
            regs.claimed(lua, "theme", &id, "theme", true, || {
                let mut reg = reg.lock().map_err(lock_err)?;
                inherit(&reg, &tbl, &mut theme)?;
                reg.replace(theme);
                Ok(())
            })
        })?;
        theme_tbl.set("replace", f)?;
    }

    // rb.ui.theme.resolve(name): the names a style passes through, for
    // `/health` and for debugging a link.
    {
        let reg = registries.themes.clone();
        let f = lua.create_function(move |_, name: String| {
            Ok(reg.lock().map_err(lock_err)?.link_chain(&name))
        })?;
        theme_tbl.set("resolve", f)?;
    }

    // rb.ui.theme.generation(): bumped whenever a theme or highlight group
    // changes.
    {
        let reg = registries.themes.clone();
        let f = lua.create_function(move |_, ()| Ok(reg.lock().map_err(lock_err)?.generation()))?;
        theme_tbl.set("generation", f)?;
    }

    // rb.ui.theme.set_theme(id)
    {
        let reg = registries.themes.clone();
        let f = lua.create_function(move |lua, id: String| {
            let first = reg.lock().map_err(lock_err)?.set_active(&id);
            let Err(not_found) = first else {
                return Ok(());
            };
            // A theme nobody registered yet may be a file on the runtime
            // path: `ui/themes/<id with _>.lua` of a plugin or of the config
            // directory. Run it, which registers it, and look again. The
            // lock is not held: the file calls `register`.
            let module = format!("rb.ui.themes.{}", id.replace('-', "_"));
            // One file name, not a path under `ui/themes/`.
            if id.contains('.') || !rb_lua::runtime_path::has_module(lua, &module)? {
                return Err(mlua::Error::RuntimeError(not_found));
            }
            lua.globals()
                .get::<mlua::Function>("require")?
                .call::<Value>(module)?;
            reg.lock()
                .map_err(lock_err)?
                .set_active(&id)
                .map_err(mlua::Error::RuntimeError)
        })?;
        theme_tbl.set("set_theme", f)?;
    }

    // rb.ui.theme.active(): the id of the active theme. Layout caches that
    // depend on how a theme looks key on it.
    {
        let reg = registries.themes.clone();
        let f = lua.create_function(move |_, ()| {
            Ok(reg
                .lock()
                .map_err(lock_err)?
                .active_id()
                .map(str::to_string))
        })?;
        theme_tbl.set("active", f)?;
    }

    // rb.ui.theme.list(): the ids of the registered themes, sorted.
    {
        let reg = registries.themes.clone();
        let f = lua.create_function(move |_, ()| {
            Ok(reg
                .lock()
                .map_err(lock_err)?
                .theme_ids()
                .map(str::to_string)
                .collect::<Vec<_>>())
        })?;
        theme_tbl.set("list", f)?;
    }

    ui.set("theme", theme_tbl)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// rb.ui.hl
// ---------------------------------------------------------------------------

/// A highlight entry as a Lua table: the pairs of its spec, or its `link`.
fn hl_entry_to_lua(lua: &Lua, entry: &crate::theme::HlEntry) -> mlua::Result<Table> {
    let out = lua.create_table()?;
    match entry {
        crate::theme::HlEntry::Link(target) => {
            out.set("link", target.as_str())?;
        }
        crate::theme::HlEntry::Spec(spec) => {
            set_hl_pairs(&out, spec)?;
        }
    }
    Ok(out)
}

/// A highlight spec as a Lua table: its pairs only.
fn hl_spec_to_lua(lua: &Lua, spec: &crate::theme::HlSpec) -> mlua::Result<Table> {
    let out = lua.create_table()?;
    set_hl_pairs(&out, spec)?;
    Ok(out)
}

fn set_hl_pairs(table: &Table, spec: &crate::theme::HlSpec) -> mlua::Result<()> {
    use super::parse_specs::HlPair;
    for (key, value) in super::parse_specs::hl_spec_pairs(spec) {
        match value {
            HlPair::Color(color) => table.set(key, color)?,
            HlPair::Flag(on) => table.set(key, on)?,
        }
    }
    Ok(())
}

pub(super) fn register_hl_namespace(
    lua: &Lua,
    ui: &Table,
    registries: &UiRegistries,
) -> mlua::Result<()> {
    let hl_tbl = lua.create_table()?;

    // rb.ui.hl.set(name, spec): the user layer without `default`, the
    // default layer with it. An empty spec clears the user entry.
    {
        let reg = registries.themes.clone();
        let loaded = registries.loaded.clone();
        let f = lua.create_function(move |_, (name, tbl): (String, Table)| {
            let who = "rb.ui.hl.set";
            let (entry, default) =
                super::parse_specs::lua_table_to_hl(who, &tbl).map_err(rt_err)?;
            let mut reg = reg.lock().map_err(lock_err)?;
            // While the config loads the themes are not all registered, so
            // the words of a user's set are judged once it is done
            // (`UiLuaHost` load, `unknown_user_words`). A default is never judged.
            if !default
                && loaded.load(std::sync::atomic::Ordering::SeqCst)
                && let Some((field, word)) = entry
                    .as_ref()
                    .and_then(|entry| reg.unknown_words(entry).into_iter().next())
            {
                return Err(mlua::Error::RuntimeError(format!(
                    "{who}: {field}: unknown color '{word}' (not a palette key of any theme or a color name)"
                )));
            }
            reg.hl_set(&name, entry, default)
                .map_err(|e| mlua::Error::RuntimeError(format!("{who}: {e}")))
        })?;
        hl_tbl.set("set", f)?;
    }

    // rb.ui.hl.get(name, { link = false? }): the resolved spec, or the
    // winning entry with its `link`, as nvim_get_hl does.
    {
        let reg = registries.themes.clone();
        let f = lua.create_function(move |lua, (name, opts): (String, Option<Table>)| {
            let raw = opts
                .and_then(|o| o.get::<Option<bool>>("link").ok().flatten())
                .unwrap_or(false);
            let reg = reg.lock().map_err(lock_err)?;
            let found = reg.resolve_hl(&name);
            if found.layer.is_none() {
                return Ok(None);
            }
            let table = match (raw, reg.hl_entry(&name)) {
                (true, Some((entry, _))) => hl_entry_to_lua(lua, &entry)?,
                _ => hl_spec_to_lua(lua, &found.spec)?,
            };
            Ok(Some(table))
        })?;
        hl_tbl.set("get", f)?;
    }

    // rb.ui.hl.list(): every group name any layer defines, sorted.
    {
        let reg = registries.themes.clone();
        let f = lua.create_function(move |_, ()| Ok(reg.lock().map_err(lock_err)?.hl_names()))?;
        hl_tbl.set("list", f)?;
    }

    // rb.ui.hl.inspect(name): the layer that wins, the names the resolution
    // walks and the resolved spec.
    {
        let reg = registries.themes.clone();
        let f = lua.create_function(move |lua, name: String| {
            let reg = reg.lock().map_err(lock_err)?;
            let found = reg.resolve_hl(&name);
            let out = lua.create_table()?;
            out.set("layer", found.layer.map(|l| l.as_str()).unwrap_or("none"))?;
            out.set(
                "link_chain",
                found.chain.iter().map(String::as_str).collect::<Vec<_>>(),
            )?;
            let resolved = lua.create_table()?;
            set_hl_pairs(&resolved, &found.spec)?;
            out.set("resolved", resolved)?;
            Ok(out)
        })?;
        hl_tbl.set("inspect", f)?;
    }

    ui.set("hl", hl_tbl)?;
    Ok(())
}
