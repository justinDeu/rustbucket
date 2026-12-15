//! Bridges between Lua values and JSON, the command context and snapshot
//! conversion, and error helpers.

use super::*;

pub(super) fn build_command_ctx(lua: &Lua, ctx_json: serde_json::Value) -> mlua::Result<Value> {
    let ctx_tbl = lua.create_table()?;

    // Populate from JSON.
    if let serde_json::Value::Object(map) = &ctx_json {
        for (k, v) in map {
            let lv = json_to_lua_value(lua, v)?;
            ctx_tbl.set(k.as_str(), lv)?;
        }
    }

    ctx_tbl.set("ipc", build_ipc_table(lua)?)?;

    // Stub ui.dispatch(action) -> { kind = "ui_action", action = ... }
    let ui_tbl = lua.create_table()?;
    let ui_dispatch = lua.create_function(|_, action: Value| Ok(action))?;
    ui_tbl.set("dispatch", ui_dispatch)?;
    ctx_tbl.set("ui", ui_tbl)?;

    Ok(Value::Table(ctx_tbl))
}

/// `ctx.ipc`: `request(name, payload)` makes the command result that sends
/// the request, `{ kind = "ipc", type = name, ...payload }`.
pub(super) fn build_ipc_table(lua: &Lua) -> mlua::Result<Table> {
    let ipc_tbl = lua.create_table()?;
    let ipc_request = lua.create_function(|lua, (name, payload): (String, Option<Table>)| {
        let result = lua.create_table()?;
        result.set("kind", "ipc")?;
        result.set("type", name)?;
        if let Some(p) = payload {
            for pair in p.pairs::<Value, Value>() {
                let (k, v) = pair?;
                result.set(k, v)?;
            }
        }
        Ok(Value::Table(result))
    })?;
    ipc_tbl.set("request", ipc_request)?;
    Ok(ipc_tbl)
}

// ---------------------------------------------------------------------------
// JSON conversion helpers
// ---------------------------------------------------------------------------

pub fn lua_value_to_json_serde(v: Value) -> Result<serde_json::Value> {
    rb_lua::json::from_lua(&v).map_err(map_lua)
}

/// JSON to a Lua value for the UI's own scripts: `null` is `nil`, because the
/// snapshot serializes every `None` as `null` and stdlib code tests such a
/// field by truthiness. See `rb_lua::json`.
pub(super) fn json_to_lua_value(lua: &Lua, v: &serde_json::Value) -> mlua::Result<Value> {
    rb_lua::json::to_lua_plain(lua, v)
}

/// The identity the state table carries for the surface contract's caches:
/// `id` says which vm it is, `_rev` says when it last changed (the wrapper
/// hashes the pair instead of walking the whole transcript) and `v` is the
/// public shape version, documented in `runtime/doc/surfaces.md`. Every
/// change the runtime makes to the table below bumps `_rev` to a fresh
/// number, so a cached hook never outlives the state it was drawn under.
static NEXT_STATE_REV: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// Stamp a freshly built state table with its identity.
pub(super) fn stamp_state(state: &Value) -> mlua::Result<()> {
    let Value::Table(state) = state else {
        return Ok(());
    };
    let rev = NEXT_STATE_REV.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    state.raw_set("id", "state")?;
    state.raw_set("_rev", rev)?;
    state.raw_set("v", 1)?;
    Ok(())
}

/// Move the state's revision on: something the runtime wrote into it
/// changed what a hook would draw.
pub(super) fn bump_state_rev(state: &Value) -> mlua::Result<()> {
    let Value::Table(state) = state else {
        return Ok(());
    };
    let rev = NEXT_STATE_REV.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    state.raw_set("_rev", rev)?;
    Ok(())
}

/// The frame fields the Rust runtime owns, written into the converted state
/// table on every frame so the serialized snapshot need not carry them: the
/// spinner's current frame (`state.ui.spinner`, the one clock every spinner
/// reads) and the transcript's scroll share (`state.transcript.scroll_pct`,
/// which Rust derives from the panel's `scroll` report and the statusline
/// reads). Both change per frame; putting them in the snapshot would dirty
/// its serialization cache on every tick. The table is reused across frames,
/// so a report that stops publishing clears the field, or the statusline
/// keeps showing the last position. Returns whether either value moved.
pub(super) fn patch_frame_fields(
    lua: &Lua,
    state: &Value,
    spinner: &str,
    scroll_pct: Option<f32>,
) -> mlua::Result<bool> {
    let Value::Table(state) = state else {
        return Ok(false);
    };
    let ui = match state.get::<Value>("ui")? {
        Value::Table(ui) => ui,
        _ => {
            let ui = lua.create_table()?;
            state.set("ui", ui.clone())?;
            ui
        }
    };
    let spinner_moved = ui.get::<Value>("spinner")? != Value::String(lua.create_string(spinner)?);
    ui.set("spinner", spinner)?;
    let scroll_value = match scroll_pct {
        Some(pct) => Value::Number(f64::from(pct)),
        None => Value::Nil,
    };
    let mut moved = spinner_moved;
    if let Value::Table(transcript) = state.get::<Value>("transcript")? {
        moved |= transcript.get::<Value>("scroll_pct")? != scroll_value;
        transcript.set("scroll_pct", scroll_value)?;
    }
    Ok(moved)
}

/// The panel ctx fields the state table carries, so a panel need not merge
/// them (and must not: writing into the shared table behind the runtime's
/// back would leave the state's revision stale). `ctx.mode` lands in
/// `state.ui.mode`, `ctx.transcript_nav` in `state.ui.nav`, `ctx.search` in
/// `state.ui.search` and `ctx.diagnostics` in `state.diagnostics` — the
/// shape `state.v = 1` documents. Returns whether any value moved.
pub(super) fn patch_panel_state_fields(
    lua: &Lua,
    state: &Value,
    ctx: &Table,
) -> mlua::Result<bool> {
    let Value::Table(state) = state else {
        return Ok(false);
    };
    let ui = match state.get::<Value>("ui")? {
        Value::Table(ui) => ui,
        _ => {
            let ui = lua.create_table()?;
            state.set("ui", ui.clone())?;
            ui
        }
    };
    let mut moved = false;
    // The mode is a scalar: compare then write.
    if let Value::String(mode) = ctx.get::<Value>("mode")? {
        moved |= ui.get::<Value>("mode")? != Value::String(mode.clone());
        ui.set("mode", mode)?;
    }
    // Nav and search arrive as fresh tables each frame: compare the fields
    // the statusline reads, then take the table by reference.
    let scalars = |tbl: &Table, keys: &[&str]| -> mlua::Result<Vec<Value>> {
        let mut out = Vec::new();
        for key in keys {
            out.push(tbl.get::<Value>(*key)?);
        }
        Ok(out)
    };
    if let Value::Table(nav) = ctx.get::<Value>("transcript_nav")? {
        let fields = ["active", "index", "count"];
        let next = scalars(&nav, &fields)?;
        let old = match ui.get::<Value>("nav")? {
            Value::Table(old) => scalars(&old, &fields)?,
            _ => vec![Value::Nil; fields.len()],
        };
        moved |= old != next;
        ui.set("nav", nav)?;
    }
    if let Value::Table(search) = ctx.get::<Value>("search")? {
        let fields = [
            "query",
            "input",
            "match_count",
            "current",
            "reverse",
            "include_collapsed",
            "earlier",
            "seek",
        ];
        let next = scalars(&search, &fields)?;
        let old = match ui.get::<Value>("search")? {
            Value::Table(old) => scalars(&old, &fields)?,
            _ => vec![Value::Nil; fields.len()],
        };
        moved |= old != next;
        ui.set("search", search)?;
    }
    // Diagnostics is the shared table both ctx and state hold: identity is
    // the exact comparison.
    let diagnostics = ctx.get::<Value>("diagnostics")?;
    if !matches!(diagnostics, Value::Nil) {
        moved |= state.get::<Value>("diagnostics")? != diagnostics;
        state.set("diagnostics", diagnostics)?;
    }
    Ok(moved)
}

/// Convert `new` to a Lua table, taking the Lua value of every entry that is
/// equal in `old_json` from `old_table` (the table built from `old_json`)
/// instead of converting it again. Descends into changed objects for `depth`
/// more levels. `kept` names arrays by dotted path with the number of leading
/// entries the caller knows are unchanged.
pub(super) fn convert_reusing(
    lua: &Lua,
    new: &serde_json::Value,
    old_json: &serde_json::Value,
    old_table: &Table,
    depth: u8,
    kept: &[(&str, usize)],
    path: &str,
) -> mlua::Result<Value> {
    let (serde_json::Value::Object(new_map), serde_json::Value::Object(old_map)) = (new, old_json)
    else {
        return json_to_lua_value(lua, new);
    };
    let table = lua.create_table()?;
    for (key, value) in new_map {
        let here = if path.is_empty() {
            key.clone()
        } else {
            format!("{path}.{key}")
        };
        let known = kept
            .iter()
            .find(|(kept_path, _)| *kept_path == here)
            .map(|(_, count)| *count);
        let converted = match (old_map.get(key), known, value) {
            // Entries the caller knows are unchanged are not compared: for the
            // messages of a long transcript the comparison costs as much as
            // converting them.
            (Some(_), Some(count), serde_json::Value::Array(items)) => {
                match old_table.get::<Value>(key.as_str())? {
                    Value::Table(old) => extend_array(lua, items, &old, count)?,
                    _ => json_to_lua_value(lua, value)?,
                }
            }
            (Some(old_value), _, _) if old_value == value => {
                old_table.get::<Value>(key.as_str())?
            }
            (Some(old_value), _, _) if depth > 1 && value.is_object() && old_value.is_object() => {
                match old_table.get::<Value>(key.as_str())? {
                    Value::Table(old_child) => {
                        convert_reusing(lua, value, old_value, &old_child, depth - 1, kept, &here)?
                    }
                    _ => json_to_lua_value(lua, value)?,
                }
            }
            _ => json_to_lua_value(lua, value)?,
        };
        table.set(key.as_str(), converted)?;
    }
    Ok(Value::Table(table))
}

/// The Lua array for `items`, taking its first `kept` entries from `old` and
/// converting only the rest. A message appended to a long transcript then
/// costs one message, not the whole history.
fn extend_array(
    lua: &Lua,
    items: &[serde_json::Value],
    old: &Table,
    kept: usize,
) -> mlua::Result<Value> {
    let kept = kept.min(old.raw_len()).min(items.len());
    if kept == items.len() && old.raw_len() == kept {
        return Ok(Value::Table(old.clone()));
    }
    let table = lua.create_table_with_capacity(items.len(), 0)?;
    for index in 1..=kept {
        table.raw_set(index, old.raw_get::<Value>(index)?)?;
    }
    for (offset, item) in items[kept..].iter().enumerate() {
        table.raw_set(kept + offset + 1, json_to_lua_value(lua, item)?)?;
    }
    Ok(Value::Table(table))
}

/// Convert a TuiSnapshot to a Lua value (for predicate callbacks).
pub(super) fn snapshot_to_lua_value(lua: &Lua, snap: &TuiSnapshot) -> mlua::Result<Value> {
    let json = serde_json::to_value(snap)
        .map_err(|e| mlua::Error::RuntimeError(format!("snapshot serialization: {e}")))?;
    json_to_lua_value(lua, &json)
}

// ---------------------------------------------------------------------------
// Layout validation helpers
// ---------------------------------------------------------------------------

pub(super) fn check_layout_panels(
    node: &LayoutNode,
    panels: &PanelRegistry,
    layout_id: &str,
) -> Result<()> {
    match node {
        LayoutNode::Container(container) => {
            check_layout_panels(&container.child, panels, layout_id)?
        }
        LayoutNode::Split(split) => {
            for child in &split.children {
                check_layout_panels(child, panels, layout_id)?;
            }
        }
        LayoutNode::Panel(panel) => {
            if panels.get(&panel.panel_id).is_none() && !panel.optional {
                return Err(anyhow!(
                    "layout '{}' references unknown panel '{}'",
                    layout_id,
                    panel.panel_id
                ));
            }
        }
    }
    Ok(())
}

pub(super) fn render_node_to_lua_value(lua: &Lua, node: &RenderNode) -> mlua::Result<Value> {
    let json = serde_json::to_value(node).map_err(|error| {
        mlua::Error::RuntimeError(format!("render node serialization: {error}"))
    })?;
    json_to_lua_value(lua, &json)
}

// ---------------------------------------------------------------------------
// Error conversion helpers
// ---------------------------------------------------------------------------

pub(super) fn lua_err(e: mlua::Error) -> anyhow::Error {
    anyhow!("{e}")
}

pub(super) fn rt_err(e: anyhow::Error) -> mlua::Error {
    mlua::Error::RuntimeError(e.to_string())
}

pub(super) fn lock_err<E: std::fmt::Display>(e: E) -> mlua::Error {
    mlua::Error::RuntimeError(format!("registry lock poisoned: {e}"))
}

pub(super) fn map_lua(e: mlua::Error) -> anyhow::Error {
    anyhow!("{e}")
}

/// Register a Rust closure as `tbl[name]` on a `rb.ui.*` namespace table.
///
/// Collapses the `lua.create_function(f)?` + `tbl.set(name, f)?` pair repeated
/// throughout [`register`] into one call; behavior is identical to the inline
/// form it replaces.
pub(super) fn set_lua_fn<F, A, R>(lua: &Lua, tbl: &Table, name: &str, f: F) -> mlua::Result<()>
where
    F: Fn(&Lua, A) -> mlua::Result<R> + mlua::MaybeSend + 'static,
    A: mlua::FromLuaMulti,
    R: mlua::IntoLuaMulti,
{
    tbl.set(name, lua.create_function(f)?)
}
