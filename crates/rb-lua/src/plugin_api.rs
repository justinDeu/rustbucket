//! `rb.plugin` beyond `name` and `root` (`lua-api.md` 1.5, plugins 3.2 and
//! 3.3): `setup`, `opts`, `read`, `info` and `list`.
//!
//! The bindings only record. A plugin's setup function waits in [`PluginApi`]
//! until the host runs it, because the host owns what needs the manifests: it
//! validates options against the manifest schema and decides when setup runs.
//! Every VM shares this file, so a plugin sees one `rb.plugin` in the daemon,
//! the session and the UI. `configure` and `disable` are gone: a plugin's
//! options and its being on or off are its entry in `rb.plugins.setup`.

use crate::attribution::{self, Owner, Root};
use crate::doc::{FnDoc, Phase, bind};
use crate::env;
use crate::json;
use crate::runtime_path::PluginRoot;
use crate::shared::lock;
use crate::vm::Vm;
use mlua::{Function, Lua, RegistryKey, Table, Value};
use serde_json::{Map, Value as Json};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// A plugin of the set, as `rb.plugin.info` and the option reads see it.
#[derive(Clone, Debug)]
pub struct KnownPlugin {
    pub name: String,
    /// What `rb.plugin.info` returns: the plugin's `PluginInfo` as JSON.
    pub info: Json,
    /// Where `rb.plugin.read` reads.
    pub root: PluginRoot,
    /// The options merged so far, sensitive keys included: the plugin's own
    /// code reads them.
    pub opts: Map<String, Json>,
}

#[derive(Default)]
struct State {
    plugins: Vec<KnownPlugin>,
    setups: BTreeMap<String, RegistryKey>,
    /// Plugins whose setup ran: they register no other.
    setup_done: std::collections::BTreeSet<String>,
    /// Plugins that ever registered a setup function, run or not.
    setup_registered: std::collections::BTreeSet<String>,
}

/// The state behind `rb.plugin`, one per VM. The host reaches it through
/// [`PluginApi::of`].
#[derive(Clone)]
pub struct PluginApi {
    state: Arc<Mutex<State>>,
}

impl PluginApi {
    /// The state of `lua`, made on first use.
    pub fn of(lua: &Lua) -> Self {
        if let Some(api) = lua.app_data_ref::<PluginApi>() {
            return api.clone();
        }
        let api = PluginApi {
            state: Arc::new(Mutex::new(State::default())),
        };
        lua.set_app_data(api.clone());
        api
    }

    /// Say which plugins the VM runs with, in load order. Replaces any set
    /// before.
    pub fn set_plugins(&self, plugins: Vec<KnownPlugin>) {
        lock(&self.state).plugins = plugins;
    }

    /// Replace the options of plugin `name`, as the host merged them.
    pub fn set_opts(&self, name: &str, opts: Map<String, Json>) {
        if let Some(plugin) = lock(&self.state)
            .plugins
            .iter_mut()
            .find(|p| p.name == name)
        {
            plugin.opts = opts;
        }
    }

    /// The options of plugin `name` as they stand, as data: a function in
    /// them is left out (see [`PluginApi::opts_with_fns`]).
    pub fn opts(&self, name: &str) -> Option<Map<String, Json>> {
        self.opts_with_fns(name)
            .map(|opts| crate::plugin_options::public_split(&BTreeMap::new(), &opts).0)
    }

    /// The options of plugin `name` with a marker where a function is.
    pub fn opts_with_fns(&self, name: &str) -> Option<Map<String, Json>> {
        lock(&self.state)
            .plugins
            .iter()
            .find(|p| p.name == name)
            .map(|p| p.opts.clone())
    }

    /// Whether plugin `name` is part of the runtime (`runtime/`, embedded in
    /// the binary), not a plugin that only has a component's name.
    pub fn is_runtime(&self, name: &str) -> bool {
        self.info(name)
            .is_some_and(|info| info["origin"]["kind"] == "runtime")
    }

    /// What the host reported of plugin `name` (its `PluginInfo` as JSON),
    /// when the VM runs it. The grant checks of the bindings read it.
    pub fn info(&self, name: &str) -> Option<Json> {
        lock(&self.state)
            .plugins
            .iter()
            .find(|p| p.name == name)
            .map(|p| p.info.clone())
    }

    /// The plugins that registered a setup function in this VM, for
    /// `rb.diag.setups`.
    pub fn registered_setups(&self) -> Vec<String> {
        lock(&self.state).setup_registered.iter().cloned().collect()
    }

    /// Whether plugin `name` registered a setup function.
    pub fn has_setup(&self, name: &str) -> bool {
        lock(&self.state).setups.contains_key(name)
    }

    /// Call plugin `name`'s setup function, once, with its options frozen.
    /// Returns `false` when it registered none. The call runs under the
    /// plugin's root and the load budget. From then on the plugin registers
    /// no setup function.
    pub fn run_setup(&self, vm: &Vm, name: &str, budget: Duration) -> mlua::Result<bool> {
        let lua = vm.lua();
        let (function, opts) = {
            let mut state = lock(&self.state);
            state.setup_done.insert(name.to_string());
            let Some(key) = state.setups.remove(name) else {
                return Ok(false);
            };
            let function: Function = lua.registry_value(&key)?;
            let opts = state
                .plugins
                .iter()
                .find(|p| p.name == name)
                .map(|p| p.opts.clone())
                .unwrap_or_default();
            (function, opts)
        };
        let table = frozen_opts(lua, &opts)?;
        let root = Root::new(Owner::Plugin(name.to_string()), format!("{name} setup"));
        vm.call_as(root, budget, "script budget exceeded", || {
            function.call::<()>(table)
        })?;
        Ok(true)
    }
}

impl PluginApi {
    /// `plugin.setup` of a spec's `config`: run plugin `name`'s own setup
    /// function, once, with `opts` (the final options when nil), as the
    /// plugin. A plugin with no setup function makes it do nothing.
    pub fn setup_caller(&self, lua: &Lua, name: &str) -> mlua::Result<Function> {
        let api = self.clone();
        let name = name.to_string();
        lua.create_function(move |lua, opts: Value| {
            let (function, stored) = {
                let mut state = lock(&api.state);
                state.setup_done.insert(name.clone());
                let Some(key) = state.setups.remove(&name) else {
                    return Ok(());
                };
                let function: Function = lua.registry_value(&key)?;
                let stored = state
                    .plugins
                    .iter()
                    .find(|p| p.name == name)
                    .map(|p| p.opts.clone())
                    .unwrap_or_default();
                (function, stored)
            };
            let opts = match &opts {
                Value::Nil => stored,
                value => match crate::opt_value::lua_to_opts(lua, value)
                    .map_err(|e| err("plugin.setup", e))?
                {
                    Json::Object(map) => map,
                    Json::Array(list) if list.is_empty() => Map::new(),
                    _ => return Err(err("plugin.setup", "opts must be a table of options")),
                },
            };
            let table = frozen_opts(lua, &opts)?;
            let root = Root::new(Owner::Plugin(name.clone()), format!("{name} setup"));
            attribution::with_root(lua, root, || function.call::<()>(table))
        })
    }
}

fn err(function: &str, reason: impl std::fmt::Display) -> mlua::Error {
    mlua::Error::RuntimeError(format!("{function}: {reason}"))
}

/// The plugin whose code is calling, or an error that names the function.
fn calling_plugin(lua: &Lua, function: &str) -> mlua::Result<String> {
    attribution::effective(lua)
        .owner
        .plugin()
        .map(str::to_string)
        .ok_or_else(|| err(function, "not called by a plugin"))
}

fn frozen_opts(lua: &Lua, opts: &Map<String, Json>) -> mlua::Result<Table> {
    let plain = crate::opt_value::opts_to_lua(lua, &Json::Object(opts.clone()))?;
    let Value::Table(table) = plain else {
        return Err(err("rb.plugin.opts", "options are not a table"));
    };
    env::bootstrap(lua)?
        .get::<Function>("module_view")?
        .call(table)
}

/// Install the functions on `rb.plugin`. [`crate::base::install`] calls it.
pub(crate) fn install(lua: &Lua, plugin: &Table) -> mlua::Result<()> {
    let api = PluginApi::of(lua);

    let state = api.clone();
    bind(
        lua,
        plugin,
        FnDoc::sig(
            "rb.plugin.setup",
            "fun(fn: fun(opts: table))",
            "Register the function that sets the plugin up. The loader calls it once per VM, right \
             after the plugin's own scripts, with the final options, unless the plugin's spec entry \
             has a `config`, which runs in its place and may call `plugin.setup(opts)`. `opts` is a \
             read-only view: test it for emptiness with `pairs`, not `next`.",
        )
        .phase(Phase::Reg),
        move |lua, function: Function| {
            let name = calling_plugin(lua, "rb.plugin.setup")?;
            let mut state = lock(&state.state);
            if state.setup_done.contains(&name) {
                return Err(err(
                    "rb.plugin.setup",
                    "the plugin's setup has run. Register it while the plugin loads",
                ));
            }
            if state.setups.contains_key(&name) {
                return Err(err(
                    "rb.plugin.setup",
                    format!("plugin {name} already registered a setup function"),
                ));
            }
            state.setup_registered.insert(name.clone());
            state
                .setups
                .insert(name, lua.create_registry_value(function)?);
            Ok(())
        },
    )?;

    let state = api.clone();
    bind(
        lua,
        plugin,
        FnDoc::sig(
            "rb.plugin.opts",
            "fun(): table",
            "The calling plugin's options, merged and validated, read-only. The user's and the \
             project's files have run before any plugin code, so they are final. The table is a \
             view: iterate it with `pairs`, because `next` and `rawget` do not see through it.",
        )
        .phase(Phase::Load),
        move |lua, ()| {
            let name = calling_plugin(lua, "rb.plugin.opts")?;
            let opts = state.opts_with_fns(&name).unwrap_or_default();
            frozen_opts(lua, &opts)
        },
    )?;

    let state = api.clone();
    bind(
        lua,
        plugin,
        FnDoc::sig(
            "rb.plugin.read",
            "fun(rel: string): string?",
            "Read a file under the calling plugin's own root.",
        )
        .phase(Phase::Load),
        move |lua, rel: String| {
            let name = calling_plugin(lua, "rb.plugin.read")?;
            Ok(lock(&state.state)
                .plugins
                .iter()
                .find(|p| p.name == name)
                .and_then(|p| p.root.read(&rel)))
        },
    )?;

    let state = api.clone();
    bind(
        lua,
        plugin,
        FnDoc::sig(
            "rb.plugin.info",
            "fun(name: string?): table?",
            "A plugin of this VM's set as the daemon reported it. The default is the calling plugin.",
        )
        .phase(Phase::Load),
        move |lua, name: Option<String>| {
            let name = match name {
                Some(name) => name,
                None => calling_plugin(lua, "rb.plugin.info")?,
            };
            let info = lock(&state.state)
                .plugins
                .iter()
                .find(|p| p.name == name)
                .map(|p| p.info.clone());
            match info {
                Some(info) => json::to_lua(lua, &info).map(Some),
                None => Ok(None),
            }
        },
    )?;

    let state = api.clone();
    bind(
        lua,
        plugin,
        FnDoc::sig(
            "rb.plugin.list",
            "fun(): table[]",
            "Every plugin of this VM's set, in load order. The runtime is no plugin and is \
             not listed: `rb.opt.<name>` holds its options.",
        )
        .phase(Phase::Load),
        move |lua, ()| {
            let rows = lua.create_table()?;
            let plugins = lock(&state.state).plugins.clone();
            let listed = plugins
                .iter()
                .filter(|plugin| plugin.info["origin"]["kind"] != "runtime");
            for (index, plugin) in listed.enumerate() {
                rows.set(index + 1, json::to_lua(lua, &plugin.info)?)?;
            }
            Ok(rows)
        },
    )?;

    for (name, signature, message) in [
        (
            "configure",
            "fun(name: string, opts: table)",
            "rb.plugin.configure is removed: give the plugin's spec entry its options, \
             rb.plugins.setup({ spec = { { \"<name>\", opts = { ... } } } })",
        ),
        (
            "disable",
            "fun(name: string)",
            "rb.plugin.disable is removed: turn the plugin off in its spec entry, \
             rb.plugins.setup({ spec = { { \"<name>\", enabled = false } } })",
        ),
    ] {
        bind(
            lua,
            plugin,
            FnDoc::sig(
                &format!("rb.plugin.{name}"),
                signature,
                "Removed. It raises and names the spec entry that replaced it.",
            )
            .phase(Phase::Load),
            move |_, _: mlua::MultiValue| -> mlua::Result<()> {
                Err(mlua::Error::RuntimeError(message.to_string()))
            },
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::env::{Env, EnvSpec};
    use crate::{Vm, VmOptions};
    use mlua::FromLuaMulti;

    fn known(name: &str, opts: Json) -> KnownPlugin {
        KnownPlugin {
            name: name.to_string(),
            info: serde_json::json!({ "name": name, "version": "1.0.0", "enabled": true }),
            root: PluginRoot::embedded(&[]),
            opts: opts.as_object().cloned().unwrap_or_default(),
        }
    }

    fn vm() -> Vm {
        let vm = Vm::new(VmOptions::default()).unwrap();
        crate::base::install(vm.lua()).unwrap();
        PluginApi::of(vm.lua()).set_plugins(vec![
            known("a", serde_json::json!({ "n": 2, "tags": ["x"] })),
            known("b", serde_json::json!({})),
        ]);
        vm
    }

    fn plugin_env(vm: &Vm, plugin: &str) -> Env {
        vm.new_env(EnvSpec::bundled(plugin)).unwrap()
    }

    /// Run `source` as an entry script of the plugin `env` belongs to.
    fn eval_in<T: FromLuaMulti>(vm: &Vm, env: &Env, source: &str) -> mlua::Result<T> {
        let name = env.chunk_name("plugin/x.lua");
        let root = Root::new(env.owner().clone(), name.clone());
        vm.with_root(root, || {
            vm.lua()
                .load(source)
                .set_name(name)
                .set_environment(env.table().clone())
                .eval::<T>()
        })
    }

    fn run_as_user(vm: &Vm, source: &str) -> mlua::Result<()> {
        let _window = vm.open_registration(Owner::User);
        vm.with_root(Root::new(Owner::User, "user:init.lua"), || {
            vm.run_chunk("user:init.lua", source, Duration::from_secs(5))
        })
    }

    #[test]
    fn setup_runs_once_with_frozen_options() {
        let vm = vm();
        let a = plugin_env(&vm, "a");
        eval_in::<()>(
            &vm,
            &a,
            r#"rb.plugin.setup(function(opts)
                 seen = { n = opts.n, tag = opts.tags[1] }
                 frozen = not pcall(function() opts.n = 3 end)
               end)"#,
        )
        .unwrap();
        let api = PluginApi::of(vm.lua());
        assert!(api.has_setup("a"));
        assert!(!api.has_setup("b"));
        assert!(api.run_setup(&vm, "a", Duration::from_secs(5)).unwrap());
        assert!(!api.run_setup(&vm, "a", Duration::from_secs(5)).unwrap());
        let (n, tag, frozen): (i64, String, bool) =
            eval_in(&vm, &a, "return seen.n, seen.tag, frozen").unwrap();
        assert_eq!((n, tag.as_str(), frozen), (2, "x", true));
    }

    #[test]
    fn opts_are_the_calling_plugins_and_a_plugin_registers_one_setup() {
        let vm = vm();
        let (a, b) = (plugin_env(&vm, "a"), plugin_env(&vm, "b"));
        let n: i64 = eval_in(&vm, &a, "return rb.plugin.opts().n").unwrap();
        assert_eq!(n, 2);
        let twice = eval_in::<()>(
            &vm,
            &b,
            "rb.plugin.setup(function() end) rb.plugin.setup(function() end)",
        )
        .unwrap_err();
        assert!(twice.to_string().contains("already registered"), "{twice}");
        let user = run_as_user(&vm, "rb.plugin.opts()").unwrap_err();
        assert!(
            user.to_string().contains("not called by a plugin"),
            "{user}"
        );
        PluginApi::of(vm.lua())
            .run_setup(&vm, "a", Duration::from_secs(5))
            .unwrap();
        let late = eval_in::<()>(&vm, &a, "rb.plugin.setup(function() end)").unwrap_err();
        assert!(late.to_string().contains("setup has run"), "{late}");
        // Its setup is the only one that ran: b's still waits.
        assert!(PluginApi::of(vm.lua()).has_setup("b"));
    }

    #[test]
    fn configure_and_disable_are_removed_and_name_the_spec_entry() {
        let vm = vm();
        let configure = run_as_user(&vm, r#"rb.plugin.configure("a", { n = 5 })"#).unwrap_err();
        assert!(
            configure.to_string().contains("opts = { ... }"),
            "{configure}"
        );
        let disable = run_as_user(&vm, r#"rb.plugin.disable("b")"#).unwrap_err();
        assert!(disable.to_string().contains("enabled = false"), "{disable}");
    }

    #[test]
    fn info_and_list_describe_the_set() {
        let vm = vm();
        let a = plugin_env(&vm, "a");
        let (mine, other, missing, listed): (String, String, bool, String) = eval_in(
            &vm,
            &a,
            r#"local names = {}
               for _, p in ipairs(rb.plugin.list()) do names[#names + 1] = p.name end
               return rb.plugin.info().name, rb.plugin.info("b").version,
                 rb.plugin.info("zzz") == nil, table.concat(names, ",")"#,
        )
        .unwrap();
        assert_eq!(
            (mine.as_str(), other.as_str(), missing, listed.as_str()),
            ("a", "1.0.0", true, "a,b")
        );
    }

    #[test]
    fn read_reaches_only_the_calling_plugins_files() {
        static FILES: &[(&str, &str)] = &[("a/data.txt", "hello"), ("b/data.txt", "other")];
        let vm = Vm::new(VmOptions::default()).unwrap();
        crate::base::install(vm.lua()).unwrap();
        let mut a = known("a", serde_json::json!({}));
        a.root = PluginRoot::embedded_under(FILES, "a/");
        PluginApi::of(vm.lua()).set_plugins(vec![a, known("b", serde_json::json!({}))]);
        let a = plugin_env(&vm, "a");
        let (text, escaped): (String, bool) = eval_in(
            &vm,
            &a,
            r#"return rb.plugin.read("data.txt"), rb.plugin.read("../b/data.txt") == nil"#,
        )
        .unwrap();
        assert_eq!(text, "hello");
        assert!(escaped);
    }
}
