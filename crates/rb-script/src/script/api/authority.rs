//! Who a binding's call belongs to, and whether that owner holds a grant
//! (plugins 6.4, 6.5).
//!
//! The owner comes from the root the host started and the chunk that called
//! (`rb_lua::attribution`). A plugin's grants come from the `PluginInfo` the
//! host gave the VM: a grant counts when the user approved it, or when the
//! plugin is bundled and enabling it approved what it declares.

use mlua::Lua;
use rb_lua::Owner;
use rb_lua::attribution::{Attribution, check_registration, effective};
use rb_lua::plugin_api::PluginApi;
use rb_schema::plugin::{GrantKind, GrantState, GrantStatus, OverrideInfo};

/// The owner of the running call.
pub struct Caller {
    attribution: Attribution,
}

impl Caller {
    /// The owner of a registration. A user or project registration made
    /// after their files finished loading is refused (plugins 6.5).
    pub fn registering(lua: &Lua, what: &str) -> mlua::Result<Self> {
        Ok(Self {
            attribution: check_registration(lua, what)?,
        })
    }

    /// The owner of any other call.
    pub fn now(lua: &Lua) -> Self {
        Self {
            attribution: effective(lua),
        }
    }

    /// The effective owner.
    pub fn owner(&self) -> &Owner {
        &self.attribution.owner
    }

    /// The owner as a key: `host`, `user`, `project` or `plugin:<name>`.
    pub fn key(&self) -> String {
        self.attribution.owner.key()
    }

    /// The plugin the call is attributed to, when it is one.
    pub fn plugin(&self) -> Option<&str> {
        self.attribution.owner.plugin()
    }

    /// The plugins whose limits the call must pass: the owner and, for a
    /// plugin calling through another's module, the plugin whose code
    /// started it.
    pub fn plugins(&self) -> impl Iterator<Item = &str> {
        self.attribution.checked().filter_map(Owner::plugin)
    }

    /// Whether the call needs no grant at all: the host's, the user's or a
    /// trusted project's.
    pub fn is_unrestricted(&self) -> bool {
        self.plugins().next().is_none()
    }

    /// The first plugin the call must pass that lacks `grant`.
    pub fn lacking(&self, lua: &Lua, grant: GrantKind, id: Option<&str>) -> Option<String> {
        self.plugins()
            .find(|plugin| !plugin_holds(lua, plugin, grant, id))
            .map(str::to_string)
    }
}

/// Whether plugin `plugin` holds `grant` (for `id`) in this VM.
pub fn plugin_holds(lua: &Lua, plugin: &str, grant: GrantKind, id: Option<&str>) -> bool {
    let Some(info) = PluginApi::of(lua).info(plugin) else {
        return false;
    };
    let Some(grants) = info
        .get("grants")
        .and_then(|grants| serde_json::from_value::<Vec<GrantState>>(grants.clone()).ok())
    else {
        return false;
    };
    grants.iter().any(|state| {
        state.grant == grant
            && matches!(state.state, GrantStatus::Approved | GrantStatus::Implicit)
            && match (&state.id, id) {
                (_, None) => true,
                // Only a result rewrite may cover every tool; a manifest
                // that says `*` for any other grant does not load.
                (Some(held), Some(id)) => {
                    held == id || (held == "*" && grant == GrantKind::ToolResultReplace)
                }
                (None, Some(_)) => false,
            }
    })
}

/// Whether plugin `plugin` declared the switch capability `name` (`ask`,
/// `model`) in this VM.
pub fn plugin_capability(lua: &Lua, plugin: &str, name: &str) -> bool {
    PluginApi::of(lua)
        .info(plugin)
        .and_then(|info| info.get("capabilities")?.get(name)?.as_bool())
        .unwrap_or(false)
}

/// What plugins did to entries other owners hold, in this VM (plugins 6.4):
/// each plugin's overrides, which `PluginInfo.overrides` lists.
#[derive(Clone, Default)]
struct OverrideLog(std::sync::Arc<std::sync::Mutex<Vec<(String, OverrideInfo)>>>);

fn override_log(lua: &Lua) -> OverrideLog {
    if let Some(log) = lua.app_data_ref::<OverrideLog>() {
        return log.clone();
    }
    let log = OverrideLog::default();
    lua.set_app_data(log.clone());
    log
}

/// Record that plugin `plugin` acted on entry `id` of `registry`, which
/// `previous_owner` holds. A repeat is recorded once.
pub fn record_override(lua: &Lua, plugin: &str, registry: &str, id: &str, previous_owner: &str) {
    let info = OverrideInfo {
        registry: registry.to_string(),
        id: id.to_string(),
        previous_owner: previous_owner.to_string(),
    };
    let log = override_log(lua);
    let mut log = log.0.lock().unwrap_or_else(|e| e.into_inner());
    if !log.iter().any(|(p, known)| p == plugin && *known == info) {
        log.push((plugin.to_string(), info));
    }
}

/// The overrides of plugin `plugin`, in the order it made them.
pub fn overrides_of(lua: &Lua, plugin: &str) -> Vec<OverrideInfo> {
    let log = override_log(lua);
    let log = log.0.lock().unwrap_or_else(|e| e.into_inner());
    log.iter()
        .filter(|(p, _)| p == plugin)
        .map(|(_, info)| info.clone())
        .collect()
}
