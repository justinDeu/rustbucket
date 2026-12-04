//! `rb.ui.action`: named UI actions a plugin registers, runs and lists.
//!
//! A registered action is a function kept in the callback table under its
//! own name, so a keymap, a command or a modal key that names it by string
//! reaches it the way it reaches any Lua action. `run` queues the action:
//! like every UI call it cannot change the runtime from inside Lua.

use super::super::*;
use super::effects::UiEffect;
use super::spec;
use super::statusline::ui_doc;
use crate::actions::ActionSpec;
use rb_lua::doc::{Phase, bind};

const MAX_ACTION_NAME: usize = 64;

fn valid_name(name: &str) -> bool {
    (1..=MAX_ACTION_NAME).contains(&name.len())
        && name.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'.' | b'-' | b':')
        })
}

pub(in crate::lua) fn register(
    lua: &Lua,
    ui: &Table,
    registries: &UiRegistries,
) -> mlua::Result<()> {
    let action = lua.create_table()?;

    let regs = registries.clone();
    bind(
        lua,
        &action,
        ui_doc(
            "rb.ui.action.register",
            "fun(name: string, fn: fun(ctx: table), opts: { description: string?, observation: boolean? }?)",
            "Add a named action. A keymap, a command or a modal key names it as a string, and `rb.ui.action.run` runs it. The name is lowercase letters, digits and `_ . - :`, up to 64 bytes, and may not be a built-in action. The function gets `ctx` with the session id and the UI state. `observation = true` lets the action run while a child's view is open, where other Lua actions are held back.",
        )
        .phase(Phase::Reg),
        move |lua, (name, func, opts): (String, mlua::Function, Option<Table>)| {
            let who = "rb.ui.action.register";
            if !valid_name(&name) {
                return Err(spec::error(
                    who,
                    format!("action name {name:?} must match [a-z0-9_.:-]{{1,{MAX_ACTION_NAME}}}"),
                ));
            }
            if is_built_in_action(&name) {
                return Err(spec::error(who, format!("'{name}' is a built-in action")));
            }
            let mut description = String::new();
            let mut observation = false;
            if let Some(opts) = &opts {
                spec::only_keys(opts, who, &["description", "observation"])?;
                description = spec::string(opts, who, "description")?.unwrap_or_default();
                observation = opts.get::<Option<bool>>("observation")?.unwrap_or(false);
            }
            let owner = rb_lua::attribution::check_registration(lua, who)?
                .owner
                .key();
            regs.claimed(lua, "action", &name, "action", false, || {
                let mut actions = regs.actions.lock().map_err(lock_err)?;
                let mut callbacks = regs.callbacks.lock().map_err(lock_err)?;
                // The callback sits under the action's own name. Another
                // callback of that name is a different thing, not a rival.
                if actions.get(&name).is_none() && callbacks.contains(&name) {
                    return Err(spec::error(
                        who,
                        format!("'{name}' is the id of another callback"),
                    ));
                }
                callbacks.register(lua, name.clone(), func)?;
                actions.replace(ActionSpec {
                    id: name.clone(),
                    description,
                    action: UiAction::LuaCallback {
                        callback_id: name.clone(),
                    },
                    palette: false,
                    source: owner,
                    observation,
                });
                Ok(())
            })
        },
    )?;

    let regs = registries.clone();
    bind(
        lua,
        &action,
        ui_doc(
            "rb.ui.action.run",
            "fun(name: string)",
            "Run an action by name once the current call is done: a built-in action such as `input.clear`, or one a plugin registered. An unknown name is an error.",
        ),
        move |_, name: String| {
            let known = is_built_in_action(&name)
                || regs.actions.lock().map_err(lock_err)?.get(&name).is_some();
            if !known {
                return Err(spec::error(
                    "rb.ui.action.run",
                    format!("no action named '{name}'"),
                ));
            }
            regs.effects.push(UiEffect::RunAction(name));
            Ok(())
        },
    )?;

    let regs = registries.clone();
    bind(
        lua,
        &action,
        ui_doc(
            "rb.ui.action.list",
            "fun(): { name: string, description: string, owner: string }[]",
            "The actions that exist, by name: the built-in ones, owned by `host`, and the ones plugins registered.",
        ),
        move |lua, ()| {
            let mut rows: Vec<(String, String, String)> = BUILTIN_ACTIONS
                .iter()
                .map(|name| (name.to_string(), String::new(), "host".to_string()))
                .collect();
            for spec in regs.actions.lock().map_err(lock_err)?.entries() {
                rows.push((
                    spec.id.clone(),
                    spec.description.clone(),
                    spec.source.clone(),
                ));
            }
            rows.sort();
            rows.dedup_by(|a, b| a.0 == b.0);
            let list = lua.create_table()?;
            for (i, (name, description, owner)) in rows.into_iter().enumerate() {
                let row = lua.create_table()?;
                row.set("name", name)?;
                row.set("description", description)?;
                row.set("owner", owner)?;
                list.set(i + 1, row)?;
            }
            Ok(list)
        },
    )?;
    ui.set("action", action)
}
