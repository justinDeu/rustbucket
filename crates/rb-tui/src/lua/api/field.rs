//! `rb.ui.field`: read and write the value of an `input` node (design
//! 5.3.1). The host owns the value; these calls reach its store directly.
//! Also the event table `on_input` gets, and the call into a panel's
//! `on_input`.

use super::super::*;
use super::effects::UiEffect;
use super::statusline::ui_doc;
use crate::runtime::win_input::{FieldOwner, InputEvent, MAX_FIELD_BYTES};
use rb_lua::doc::bind;

/// The `ev` table of `on_input(ctx, ev)`.
pub(in crate::lua) fn event_table(lua: &Lua, ev: &InputEvent) -> mlua::Result<Table> {
    let t = lua.create_table()?;
    t.set("id", ev.id.as_str())?;
    t.set("kind", ev.kind)?;
    t.set("value", ev.value.as_str())?;
    t.set("cursor", ev.cursor)?;
    Ok(t)
}

/// The window or panel a call names, which must exist.
pub(in crate::lua) fn owner(
    regs: &UiRegistries,
    who: &str,
    value: Value,
) -> mlua::Result<FieldOwner> {
    match value {
        Value::Integer(id) => {
            let known = u64::try_from(id).ok().filter(|id| {
                regs.windows
                    .lock()
                    .map(|t| t.specs.contains_key(id))
                    .unwrap_or(false)
            });
            known
                .map(FieldOwner::Win)
                .ok_or_else(|| mlua::Error::RuntimeError(format!("{who}: no window {id}")))
        }
        Value::String(s) => {
            let id = s.to_str()?.to_string();
            if regs.panels.lock().map_err(lock_err)?.get(&id).is_none() {
                return Err(mlua::Error::RuntimeError(format!("{who}: no panel {id:?}")));
            }
            Ok(FieldOwner::Panel(id))
        }
        other => Err(mlua::Error::RuntimeError(format!(
            "{who}: the owner is a window id or a panel id, got {}",
            other.type_name()
        ))),
    }
}

pub(in crate::lua) fn field_id(who: &str, id: &str) -> mlua::Result<()> {
    if id.is_empty() || id.len() > 64 || id.contains(char::is_control) {
        return Err(mlua::Error::RuntimeError(format!(
            "{who}: field id must be 1 to 64 bytes without control characters, got {id:?}"
        )));
    }
    Ok(())
}

pub(in crate::lua) fn register(
    lua: &Lua,
    ui: &Table,
    registries: &UiRegistries,
) -> mlua::Result<()> {
    let field = lua.create_table()?;

    let regs = registries.clone();
    bind(
        lua,
        &field,
        ui_doc(
            "rb.ui.field.get",
            "fun(owner: integer|string, id: string): { value: string, cursor: integer }?",
            "The value of the `input` node `id` in window `owner` (an id) or panel `owner` (a name), with its cursor as a 0-based byte offset. nil before the field was drawn or set.",
        ),
        move |lua, (who_owns, id): (Value, String)| {
            let who = "rb.ui.field.get";
            let owner = owner(&regs, who, who_owns)?;
            let store = regs.inputs.lock().map_err(lock_err)?;
            let Some(field) = store.field(&owner, &id) else {
                return Ok(Value::Nil);
            };
            let t = lua.create_table()?;
            t.set("value", field.value.as_str())?;
            t.set("cursor", field.cursor)?;
            Ok(Value::Table(t))
        },
    )?;

    let regs = registries.clone();
    bind(
        lua,
        &field,
        ui_doc(
            "rb.ui.field.set",
            "fun(owner: integer|string, id: string, value: string, cursor?: integer)",
            "Replace the value of the `input` node `id` in window `owner` (an id) or panel `owner` (a name). `cursor` is a 0-based byte offset, default the end. The value is folded as a paste is (a one-line field keeps no line break or tab) and cut at the node's `max_bytes` on a char boundary; a field not drawn yet takes it in place of its `default`, raw, and both apply at its first draw. Fires no event and calls no `render`. An unknown window or panel is an error.",
        ),
        move |_, (who_owns, id, value, cursor): (Value, String, String, Option<i64>)| {
            let who = "rb.ui.field.set";
            let owner = owner(&regs, who, who_owns)?;
            field_id(who, &id)?;
            if value.len() > MAX_FIELD_BYTES {
                return Err(mlua::Error::RuntimeError(format!(
                    "{who}: value is {} bytes, at most {MAX_FIELD_BYTES}",
                    value.len()
                )));
            }
            let cursor = match cursor {
                Some(c) if c < 0 => {
                    return Err(mlua::Error::RuntimeError(format!(
                        "{who}: cursor must be 0 or more, got {c}"
                    )));
                }
                other => other.map(|c| c as usize),
            };
            if !regs
                .inputs
                .lock()
                .map_err(lock_err)?
                .set(owner, &id, value, cursor)
            {
                return Err(mlua::Error::RuntimeError(format!(
                    "{who}: at most {} fields per window or panel",
                    crate::runtime::win_input::MAX_FIELDS
                )));
            }
            regs.effects.push(UiEffect::RequestRedraw);
            Ok(())
        },
    )?;

    ui.set("field", field)
}

impl UiLuaHost {
    /// Run panel `panel`'s `on_input(ctx, ev)`. Its result is a command
    /// result, as a window key function's.
    pub fn call_panel_input(
        &self,
        callback: &str,
        panel: &str,
        state: &Value,
        ev: &InputEvent,
    ) -> Result<crate::lua::CommandResult> {
        let func = self
            .registries
            .callbacks
            .lock()
            .map_err(|e| anyhow!("callback table poisoned: {e}"))?
            .function(&self.lua, callback)
            .map_err(lua_err)?
            .ok_or_else(|| anyhow!("callback '{callback}' not found"))?;
        let ctx = self.lua.create_table().map_err(lua_err)?;
        ctx.set("panel", panel).map_err(lua_err)?;
        ctx.set("state", state.clone()).map_err(lua_err)?;
        ctx.set("focused", true).map_err(lua_err)?;
        let ev = event_table(&self.lua, ev).map_err(lua_err)?;
        let deadline =
            Instant::now() + std::time::Duration::from_millis(self.budget.command_callback_ms);
        let raw: Value = with_deadline(&self.lua, deadline, || func.call::<Value>((ctx, ev)))
            .map_err(|e| anyhow!("panel on_input '{callback}': {e}"))?;
        if matches!(raw, Value::Boolean(_)) {
            return Ok(crate::lua::CommandResult::None);
        }
        super::super::render_node::command_result_from_lua_value(raw)
    }
}
