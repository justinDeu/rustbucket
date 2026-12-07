//! Calls of the user's and the project's `init.lua` on what plugins register.
//!
//! `init.lua` runs before any plugin, as Neovim's does, so a mode, an agent,
//! a tool or a command a plugin registers is not there yet. A call that
//! changes one (`get_mode("dangerous"):deny{...}`, `rb.agents.patch`,
//! `rb.permissions.disable`, `rb.tools.disable`, `rb.commands.disable`, ...)
//! is recorded while the file runs and applied
//! once every plugin's `config` has run, before the `after/` files, in the
//! order the files made them. A mode handle on a mode that is not there yet
//! is a stand-in: calls on it chain and are recorded; a read raises, since
//! there is nothing to read until the plugin registers it. A stand-in kept
//! past the file acts on the real mode. `rb.agents.get` and `rb.tools.get`
//! give what the file's own layer registered and raise for anything else.
//! A call whose target is still missing when it applies is an error of the
//! file and line that made it, unless a plugin failed to load: the target
//! may be one that plugin would have registered, so the call is skipped with
//! a warning that names the failed plugins. `rb.prompt` is left alone: the sections a file changes at
//! load are the host's own, there before any file runs, and a call on one
//! is checked on the spot.

use super::LuaHost;
use super::loader::{ConfigError, Problem};
use mlua::{Function, Lua, Table, Value};
use rb_lua::{Owner, Root};
use rb_schema::plugin::{Phase, Severity};
use std::collections::BTreeSet;

/// The wrappers, as host Lua. `deferring()` says whether the caller is the
/// user's or the project's `init.lua` while it runs; `where_()` gives the
/// caller's owner and `file:line`.
const WRAPPERS: &str = r#"
local deferring, where_, intents = ...
local proxies = setmetatable({}, { __mode = "k" })

local function refuse(what)
  error(what .. " is registered by a plugin; read it in after/init.lua or a spec config", 3)
end

local function resolve(value)
  local resolver = proxies[value]
  if resolver then
    return resolver()
  end
  return value
end

local function resolve_all(args)
  local out = { n = args.n }
  for i = 1, args.n do
    out[i] = resolve(args[i])
  end
  return out
end

local function defer(run)
  local owner, at = where_()
  intents[#intents + 1] = { owner = owner, at = at, run = run }
end

-- A value read from something a plugin registers. In `init.lua`
-- assignments are kept and applied to the real value, and reads raise.
-- Once the files have loaded it is the real value, made once.
local function value_proxy(what, base)
  local sets = {}
  local made
  local function real()
    if made == nil then
      made = base()
      for _, kv in ipairs(sets) do
        made[kv[1]] = resolve(kv[2])
      end
      sets = {}
    end
    return made
  end
  local proxy = setmetatable({}, {
    __index = function(_, key)
      if deferring() then refuse(what) end
      return real()[key]
    end,
    __newindex = function(_, key, value)
      if deferring() then
        sets[#sets + 1] = { key, value }
      else
        real()[key] = resolve(value)
      end
    end,
    __pairs = function()
      if deferring() then refuse(what) end
      return next, real(), nil
    end,
    __len = function()
      if deferring() then refuse(what) end
      return #real()
    end,
    __metatable = false,
  })
  proxies[proxy] = real
  return proxy
end

local function deferred(real)
  return function(...)
    if deferring() then
      local args = table.pack(...)
      defer(function()
        local resolved = resolve_all(args)
        return real(table.unpack(resolved, 1, resolved.n))
      end)
      return nil
    end
    local resolved = resolve_all(table.pack(...))
    return real(table.unpack(resolved, 1, resolved.n))
  end
end

local perms = rb.permissions
if type(perms) == "table" then
  local get_mode = perms.get_mode
  local function mode_proxy(name)
    local what = "mode " .. string.format("%q", name)
    local methods = {}
    for _, method in ipairs({ "allow", "ask", "deny", "remove", "replace" }) do
      methods[method] = function(self, ...)
        local args = table.pack(...)
        local function run()
          local handle = get_mode(name)
          local resolved = resolve_all(args)
          return handle[method](handle, table.unpack(resolved, 1, resolved.n))
        end
        -- A stand-in kept past `init.lua` acts on the mode at once, or
        -- raises when no plugin registered it.
        if deferring() then
          defer(run)
        else
          run()
        end
        return self
      end
    end
    methods.clone = function(_, overrides)
      if not deferring() then
        return get_mode(name):clone(resolve(overrides))
      end
      return value_proxy(what, function()
        local handle = get_mode(name)
        return handle:clone(resolve(overrides))
      end)
    end
    local proxy = setmetatable({}, {
      __index = function(_, key)
        if key == "name" then return name end
        local method = methods[key]
        if method then return method end
        if deferring() then refuse(what) end
        local handle = get_mode(name)
        local value = handle[key]
        if type(value) ~= "function" then return value end
        return function(_, ...) return value(handle, ...) end
      end,
      __newindex = function() refuse(what) end,
      __metatable = false,
    })
    proxies[proxy] = function() return get_mode(name) end
    return proxy
  end
  perms.get_mode = function(name)
    if deferring() then
      local ok, handle = pcall(get_mode, name)
      if ok then return handle end
      return mode_proxy(name)
    end
    return get_mode(name)
  end
  local register_mode = perms.register_mode
  perms.register_mode = function(name, spec, ...)
    if deferring() and proxies[spec] then
      local rest = table.pack(...)
      defer(function()
        return register_mode(name, resolve(spec), table.unpack(rest, 1, rest.n))
      end)
      return nil
    end
    return register_mode(name, resolve(spec), ...)
  end
  perms.disable = deferred(perms.disable)
  perms.enable = deferred(perms.enable)
end

-- `get` of something a plugin registers: in `init.lua`, the value when it
-- is there already (the user's own), else an error that names what to use, so
-- a typo or a test for absence does not pass for a value.
local function deferred_get(namespace, kind, change)
  local get = namespace.get
  namespace.get = function(name, ...)
    local value = get(name, ...)
    if value == nil and deferring() then
      error(string.format(
        "%s %q is registered by a plugin; use %s or read it in after/init.lua or a spec config",
        kind, name, change), 2)
    end
    return value
  end
end

local agents = rb.agents
if type(agents) == "table" then
  deferred_get(agents, "agent", "rb.agents.patch")
  agents.patch = deferred(agents.patch)
  agents.unregister = deferred(agents.unregister)
end
local tools = rb.tools
if type(tools) == "table" then
  deferred_get(tools, "tool", "rb.tools.disable")
  tools.disable = deferred(tools.disable)
  tools.unregister = deferred(tools.unregister)
end
local commands = rb.commands
if type(commands) == "table" then
  commands.disable = deferred(commands.disable)
  commands.unregister = deferred(commands.unregister)
end
"#;

/// Where the intents wait, in the Lua registry.
struct Intents(mlua::RegistryKey);

/// Wrap the registry calls of `lua` so that `init.lua` records them.
pub(super) fn install(lua: &Lua) -> mlua::Result<()> {
    let intents = lua.create_table()?;
    let deferring = lua.create_function(|lua, ()| {
        let in_init = rb_lua::plugin_spec::SpecApi::of(lua).layer().is_some();
        let owner = rb_lua::attribution::effective(lua).owner;
        Ok(in_init && matches!(owner, Owner::User | Owner::Project))
    })?;
    let where_ = lua.create_function(|lua, ()| {
        let owner = rb_lua::attribution::effective(lua).owner.key();
        let at = rb_lua::attribution::caller_location(lua)
            .unwrap_or_else(|| rb_lua::attribution::current_root(lua).label);
        Ok((owner, at))
    })?;
    rb_lua::attribution::host_chunk(lua, WRAPPERS).call::<()>((
        deferring,
        where_,
        intents.clone(),
    ))?;
    let key = lua.create_registry_value(intents)?;
    lua.set_app_data(Intents(key));
    Ok(())
}

impl LuaHost {
    /// Apply what the init files recorded, in the order they recorded it,
    /// each as the owner that made it. One that fails is an error of the
    /// file and line that made it, and the rest apply. One whose target is
    /// missing is a warning instead when it is the target of a plugin in
    /// `failed` (`could_have` says whether that plugin names it): that
    /// plugin did not load, so the target is not there. Any other missing
    /// target stays an error, with a hint that names the failed plugins.
    pub(super) fn apply_intents(
        &self,
        errors: &mut Vec<ConfigError>,
        failed: &BTreeSet<String>,
        could_have: &dyn Fn(&str, &str) -> bool,
        problems: &mut Vec<Problem>,
    ) {
        let intents: Option<Table> = self
            .lua
            .app_data_ref::<Intents>()
            .and_then(|key| self.lua.registry_value(&key.0).ok());
        let Some(intents) = intents else {
            return;
        };
        let entries: Vec<Table> = intents
            .sequence_values::<Table>()
            .filter_map(Result::ok)
            .collect();
        let _ = intents.clear();
        for entry in entries {
            let owner = Owner::from_key(&entry.get::<String>("owner").unwrap_or_default());
            let at: String = entry.get("at").unwrap_or_default();
            let Ok(run) = entry.get::<Function>("run") else {
                continue;
            };
            self.set_hook_owner(&owner.key());
            let _window = self.vm.open_registration(owner.clone());
            let ran = self.vm.call_as(
                Root::new(owner.clone(), at.clone()),
                self.vm.budgets().load,
                "script budget exceeded",
                || run.call::<Value>(()),
            );
            if let Err(error) = ran {
                let text =
                    rb_lua::runtime_path::expand_chunk_names(self.lua(), &error.to_string(), &[]);
                let first = text.lines().next().unwrap_or_default().to_string();
                let mut hint = String::new();
                if !failed.is_empty()
                    && let Some(target) = missing_target(&text)
                {
                    let owners: Vec<&str> = failed
                        .iter()
                        .map(String::as_str)
                        .filter(|plugin| could_have(plugin, &target))
                        .collect();
                    if owners.is_empty() {
                        hint = format!(
                            "\n(plugin {} failed to load, but none of them names {target})",
                            failed.iter().cloned().collect::<Vec<_>>().join(", ")
                        );
                    } else {
                        let plugins = owners.join(", ");
                        problems.push((
                            None,
                            super::loader::diagnostic(
                                None,
                                super::loader::config_layer(&owner),
                                Severity::Warning,
                                Phase::Load,
                                Some(&at),
                                format!(
                                    "skipped, its target is missing and plugin {plugins} failed to \
                                 load: {first}"
                                ),
                            ),
                        ));
                        continue;
                    }
                }
                errors.push(ConfigError {
                    path: at,
                    message: format!("applied once the plugins loaded: {text}{hint}"),
                });
            }
        }
    }
}

/// The name an intent's error says is not registered, when it says so.
fn missing_target(message: &str) -> Option<String> {
    for marker in [
        "unknown permission mode",
        "unknown agent",
        "no tool named",
        "unknown command",
        "no command named",
    ] {
        if let Some(at) = message.find(marker) {
            let rest = message[at + marker.len()..].trim_start_matches([':', ' ', '\'', '"', '`']);
            let name: String = rest
                .chars()
                .take_while(|c| !c.is_whitespace() && !matches!(c, '\'' | '"' | '`' | ','))
                .collect();
            return Some(if name.is_empty() {
                marker.to_string()
            } else {
                name
            });
        }
    }
    None
}
