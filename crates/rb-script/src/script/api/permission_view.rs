//! `rb.permissions.effective` and `rb.permissions.prune`: what `/permissions`
//! shows and the one change it makes. The rows come from the engine, which
//! holds the session's card answers; the runtime's `permissions` component
//! answers the UI's requests with them (`rb.rpc.register`).

use super::{Json, callback_session, host::Bridge};
use mlua::Lua;
use rb_lua::doc::{FnDoc, Phase, VmKind};
use std::sync::Arc;

pub fn install(lua: &Lua, bridge: Arc<Bridge>) -> mlua::Result<()> {
    let ns = super::child_table(&rb_lua::rb_table(lua)?, lua, "permissions")?;

    let what = "rb.permissions.effective";
    let host = bridge.clone();
    let effective = rb_lua::actor::waiting_function(lua, what, move |lua, ()| {
        let session = callback_session(lua, what)?;
        let run = host.get(what)?.permission_rules(&session);
        Ok(async move { run.await.map(Json) })
    })?;
    ns.set("effective", effective)?;
    rb_lua::doc::register(
        lua,
        FnDoc::sig(
            what,
            "fun(): { mode: string, default: string, rules: table[] }",
            "Every rule in effect for the callback's session, in the order they decide: the \
             rules the config files wrote (rb.permissions.allow, ask, deny), the mode's rules, \
             then the card answers. Each row has `id`, `effect`, `source` (`user`, `project`, \
             `project_local`, `mode`, `state`, `session`, `legacy`), `origin` (the file and line, \
             or the mode), `summary`, `reason`, `lua` (the line that writes it in init.lua), \
             `prunable`, `covered_by` and `shadowed_by` (the id of the rule that makes it \
             redundant or beats it). `legacy` rows are answers an earlier build kept under no \
             project; they apply nowhere.",
        )
        .phase(Phase::Run)
        .vms(&[VmKind::Session]),
    )?;

    let what = "rb.permissions.prune";
    let host = bridge;
    let prune = rb_lua::actor::waiting_function(lua, what, move |lua, id: String| {
        let session = callback_session(lua, what)?;
        let run = host.get(what)?.prune_permission_rule(&session, &id);
        Ok(run)
    })?;
    ns.set("prune", prune)?;
    rb_lua::doc::register(
        lua,
        FnDoc::sig(
            what,
            "fun(id: string): boolean",
            "Drop the card answer `id` (a row of rb.permissions.effective whose `prunable` is \
             true) from the session, and from state.json when it is kept there. Returns whether \
             there was one. A rule written in Lua stays: edit the file.",
        )
        .phase(Phase::Run)
        .vms(&[VmKind::Session]),
    )?;
    Ok(())
}
