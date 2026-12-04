//! `rb.ui.plugin_state` (`lua-api.md` 19.14): the latest payload a plugin's
//! daemon half sent with `rb.emit`.
//!
//! The runtime mirrors what the view holds for the session, so a handler can
//! read it outside a render. A render context has the same data as
//! `ctx.state.plugins[plugin][name]`.

use super::super::*;
use rb_lua::doc::{FnDoc, Phase, VmKind, bind};

/// The payloads of the session the UI shows, by plugin and name.
#[derive(Default)]
pub struct PluginState {
    payloads: BTreeMap<String, BTreeMap<String, serde_json::Value>>,
}

impl PluginState {
    /// Keep `payload` for (`plugin`, `name`). Null takes the name away.
    pub fn set(&mut self, plugin: &str, name: &str, payload: serde_json::Value) {
        if payload.is_null() {
            if let Some(names) = self.payloads.get_mut(plugin) {
                names.remove(name);
                if names.is_empty() {
                    self.payloads.remove(plugin);
                }
            }
            return;
        }
        self.payloads
            .entry(plugin.to_string())
            .or_default()
            .insert(name.to_string(), payload);
    }

    /// Hold `payloads` and nothing else: the view's set, after a session
    /// opened, was attached, or sent one more payload.
    pub fn replace(&mut self, payloads: BTreeMap<String, BTreeMap<String, serde_json::Value>>) {
        self.payloads = payloads;
    }

    pub fn get(&self, plugin: &str, name: &str) -> Option<&serde_json::Value> {
        self.payloads.get(plugin)?.get(name)
    }
}

pub(in crate::lua) fn register(
    lua: &Lua,
    ui: &Table,
    registries: &UiRegistries,
) -> mlua::Result<()> {
    let state = registries.plugin_state.clone();
    bind(
        lua,
        ui,
        FnDoc::sig(
            "rb.ui.plugin_state",
            "fun(plugin: string, name: string): json",
            "The latest payload the plugin's daemon half sent with `rb.emit` under `name` for the session on \
             screen, or nil. A render context has the same data as `ctx.state.plugins[plugin][name]`.",
        )
        .phase(Phase::Run)
        .vms(&[VmKind::Ui]),
        move |lua, (plugin, name): (String, String)| {
            let payload = state
                .lock()
                .map_err(lock_err)?
                .get(&plugin, &name)
                .cloned();
            match payload {
                Some(payload) => json_to_lua_value(lua, &payload),
                None => Ok(Value::Nil),
            }
        },
    )
}
