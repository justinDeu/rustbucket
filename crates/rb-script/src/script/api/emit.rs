//! `rb.emit` (`lua-api.md` 16): a payload for the plugin's UI half.
//!
//! The payload goes to the callback's session as `ServerEvent::Plugin`, and
//! the daemon keeps the latest one per plugin and name for clients that
//! attach later (plugins A14). Core code never reads it: what a payload means
//! is between the two halves of a plugin.

use super::host::Bridge;
use super::{callback_session, channel_name, fail};
use mlua::{Lua, Value};
use rb_lua::doc::{FnDoc, Phase, VmKind};
use std::sync::Arc;

const WHAT: &str = "rb.emit";

pub fn install(lua: &Lua, bridge: Arc<Bridge>) -> mlua::Result<()> {
    let rb = rb_lua::rb_table(lua)?;
    rb.set(
        "emit",
        lua.create_function(move |lua, (name, payload): (String, Value)| {
            let session = callback_session(lua, WHAT)?;
            let owner = rb_lua::attribution::effective(lua).owner;
            let plugin = channel_name(&owner).ok_or_else(|| {
                fail(
                    WHAT,
                    "only a plugin, the user's files and the project's files send payloads",
                )
            })?;
            let payload = rb_lua::json::from_lua(&payload)
                .map_err(|e| fail(WHAT, format!("payload: {e}")))?;
            bridge
                .get(WHAT)?
                .emit(&session, &plugin, &name, payload)
                .map_err(|e| fail(WHAT, e))
        })?,
    )?;
    rb_lua::doc::register(
        lua,
        FnDoc::sig(
            "rb.emit",
            "fun(name: string, payload: json)",
            "Send a payload to the plugin's UI half, for the session the running callback serves. The \
             daemon keeps the latest payload per plugin and name (64 KiB each, 1 MiB per session) and \
             sends the set to a client that attaches later. The client holds it at \
             `state.plugins[<plugin>][name]`. A payload of nil clears the name. An oversized payload \
             raises and the earlier one stands.",
        )
        .phase(Phase::Run)
        .vms(&[VmKind::Session]),
    )
}
