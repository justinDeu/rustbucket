//! The environment a plugin's scripts run in (plugins 2.4, 6.3).
//!
//! Every enabled plugin gets one environment: the reduced standard library
//! (no `io`, `debug`, `package`, `dofile`, `loadfile`, `collectgarbage` and no
//! `os` beyond `time`, `clock` and `date`), its own `require`, `load` and
//! `coroutine`, and a read-only view of `rb` that hides the namespaces its
//! manifest did not declare as capabilities. The user's own `init.lua` keeps
//! the full library. The reduced library is a review aid, not a sandbox for
//! hostile code (plugins 6.6). Leaving out `process` hides `rb.process` and
//! nothing more: `rb.hooks.register_command` starts programs with no
//! capability check (lua-api.md), so an undeclared capability is no promise
//! that a plugin runs nothing.
//!
//! The loader (`loader.rs`) makes the environments and runs the scripts in
//! them, in its order.

use super::LuaHost;
use crate::plugins::{ResolvedPlugin, ResolvedSet};
use anyhow::{Result, anyhow};
use rb_lua::EnvSpec;
use rb_schema::plugin::{Capabilities, Phase, PluginOrigin, Severity};

/// A plugin script that did not run to the end, as the transcript names it.
#[derive(Clone, Debug)]
pub struct EntryFailure {
    pub plugin: String,
    /// The script, such as `plugin/a.lua`. Empty for a failed setup.
    pub file: String,
    pub message: String,
}

/// The `rb` namespaces a capability opens. A plugin that did not declare the
/// capability does not see them.
const GATED: [(&str, &str); 6] = [
    ("fs", "fs"),
    ("process", "process"),
    ("net", "http"),
    ("model", "model"),
    ("ask", "ask"),
    ("env", "env"),
];

/// The namespaces `capabilities` leaves out of a plugin's `rb`.
pub fn hidden_namespaces(capabilities: &Capabilities) -> Vec<&'static str> {
    GATED
        .iter()
        .filter(|(capability, _)| match *capability {
            "fs" => capabilities.fs.read.is_none() && capabilities.fs.write.is_none(),
            "process" => capabilities.process.is_none(),
            "net" => capabilities.net.is_none(),
            "model" => !capabilities.model,
            "ask" => !capabilities.ask,
            _ => capabilities.env.is_none(),
        })
        .map(|(_, namespace)| *namespace)
        .collect()
}

/// The environment of `plugin`. A plugin the user or a project gave by
/// directory takes the session scheme, as its chunk names do (plugins 2.5).
fn env_spec(plugin: &ResolvedPlugin) -> EnvSpec {
    let name = plugin.name();
    let spec = match &plugin.info.origin {
        PluginOrigin::Runtime | PluginOrigin::Bundled => EnvSpec::bundled(name),
        PluginOrigin::Installed { rev } => EnvSpec::installed(name, rev),
        PluginOrigin::User | PluginOrigin::Project { .. } | PluginOrigin::Session => {
            EnvSpec::session(name)
        }
    };
    spec.hide(&hidden_namespaces(&plugin.info.capabilities))
}

/// The scripts and setups of `set` that failed while it loaded: the errors
/// the loader recorded against a plugin.
pub fn entry_failures(set: &ResolvedSet) -> Vec<EntryFailure> {
    set.plugins
        .iter()
        .flat_map(|plugin| {
            plugin
                .info
                .diagnostics
                .iter()
                .filter(|d| d.severity == Severity::Error)
                .filter(|d| matches!(d.phase, Phase::Load | Phase::Setup))
                .map(|d| EntryFailure {
                    plugin: plugin.name().to_string(),
                    file: d.file.clone().unwrap_or_default(),
                    message: d.message.lines().next().unwrap_or_default().to_string(),
                })
        })
        .collect()
}

impl LuaHost {
    /// Make the environment of `plugin`. Every plugin's comes before any
    /// script runs, because a plugin's module runs in its owner's
    /// environment, which must exist when another plugin requires it.
    pub fn make_plugin_env(&self, plugin: &ResolvedPlugin) -> Result<()> {
        self.vm
            .new_env(env_spec(plugin))
            .map(|_| ())
            .map_err(|e| anyhow!("{}: no environment: {e}", plugin.name()))
    }

    /// Run the script at `rel` of `plugin` in the plugin's environment, under
    /// the load budget.
    pub fn run_plugin_entry(&self, plugin: &str, rel: &str, source: &str) -> Result<()> {
        let env = rb_lua::env::env_of(&self.lua, &rb_lua::Owner::Plugin(plugin.to_string()))
            .ok()
            .flatten()
            .ok_or_else(|| anyhow!("{plugin}: no environment"))?;
        self.vm
            .run_chunk_in(&env, rel, source, self.vm.budgets().load)
            .map_err(|e| anyhow!("{}: {e}", env.chunk_name(rel)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugins::discover::{PluginSources, Scope};
    use serde_json::json;
    use std::path::{Path, PathBuf};

    fn write(dir: &Path, rel: &str, text: &str) {
        let path = dir.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn plugin(
        parent: &Path,
        name: &str,
        manifest: serde_json::Value,
        scripts: &[(&str, &str)],
    ) -> PathBuf {
        let dir = parent.join(name);
        let mut manifest = manifest;
        manifest["name"] = json!(name);
        manifest["default_enabled"] = json!(true);
        write(&dir, "plugin.json", &manifest.to_string());
        for (rel, text) in scripts {
            write(&dir, rel, text);
        }
        dir
    }

    fn discovery_of(dirs: Vec<PathBuf>) -> crate::plugins::discover::Discovery {
        let tmp = tempfile::tempdir().unwrap();
        crate::plugins::discover::discover(
            &PluginSources {
                bundled: &[],
                config_dir: tmp.path(),
                approvals: Vec::new(),
            },
            Scope::Session {
                cwd: tmp.path(),
                dirs: &dirs,
                project_trusted: false,
            },
            "2026-10-05T12:00:00.000Z",
        )
    }

    fn set_of(dirs: Vec<PathBuf>) -> crate::plugins::discover::Discovery {
        discovery_of(dirs)
    }

    /// Load the plugins of `discovery` the way a session does, with no user
    /// files.
    fn load(discovery: &crate::plugins::discover::Discovery) -> crate::script::loader::Loaded {
        crate::script::loader::load(&crate::script::loader::LoadPlan {
            kind: rb_lua::doc::VmKind::Session,
            discovery,
            user_init: None,
            project: None,
            exec: rb_tools::exec::Exec::local(),
            skills: Default::default(),
            cwd: None,
            context: Default::default(),
        })
        .expect("load")
    }

    fn has_mode(loaded: &crate::script::loader::Loaded, mode: &str) -> bool {
        rb_tools::permissions::PermissionEngine::new(loaded.host.registry()).has_mode(mode)
    }

    #[test]
    fn a_capability_not_declared_hides_its_namespace() {
        let mut caps = Capabilities::default();
        assert_eq!(
            hidden_namespaces(&caps),
            ["fs", "process", "http", "model", "ask", "env"]
        );
        caps.process = rb_schema::plugin::Access::Only(vec!["git".to_string()]);
        caps.net = rb_schema::plugin::Access::Any;
        caps.model = true;
        assert_eq!(hidden_namespaces(&caps), ["fs", "ask", "env"]);
        caps.fs.read = rb_schema::plugin::Access::Any;
        assert_eq!(hidden_namespaces(&caps), ["ask", "env"]);
    }

    #[test]
    fn a_plugins_rb_view_shows_the_namespaces_it_declared_and_nothing_else() {
        let host = LuaHost::new().unwrap();
        // The namespaces themselves arrive with `lua-host-api`: stand-ins
        // show what the view hides.
        host.lua()
            .load(
                r#"rb.process = { which = function() return true end }
                   rb.http = { get = function() end }
                   rb.env = { get = function() end }
                   rb.fs = { read = function() end }"#,
            )
            .exec()
            .unwrap();
        let script = r#"
local seen = {}
for _, ns in ipairs({ "fs", "process", "http", "model", "ask", "env" }) do
  if rb[ns] ~= nil then seen[#seen + 1] = ns end
end
rb.permissions.register_mode("saw_" .. table.concat(seen, "_"), { label = "P", description = "d", default = "ask", rules = {} })
"#;
        let tmp = tempfile::tempdir().unwrap();
        let dirs = vec![
            plugin(tmp.path(), "plain", json!({}), &[("plugin/a.lua", script)]),
            plugin(
                tmp.path(),
                "capable",
                json!({ "capabilities": { "process": ["git"], "net": ["example.org"] } }),
                &[("plugin/a.lua", script)],
            ),
        ];
        host.load_set(&set_of(dirs).resolve()).expect("load");
        let engine = rb_tools::permissions::PermissionEngine::new(host.registry());
        assert!(engine.has_mode("saw_"), "a plugin with no capability");
        assert!(
            engine.has_mode("saw_process_http"),
            "a plugin with process and net"
        );
    }

    #[test]
    fn entry_scripts_run_in_byte_order_and_the_environments_all_exist_first() {
        let tmp = tempfile::tempdir().unwrap();
        let first = plugin(
            tmp.path(),
            "first",
            json!({}),
            &[
                (
                    "plugin/b.lua",
                    r#"local m = require("first.mod"); m.order = m.order .. "b""#,
                ),
                (
                    "plugin/a.lua",
                    r#"local m = require("first.mod"); m.order = m.order .. "a""#,
                ),
                ("lua/first/mod.lua", "return { order = '' }"),
            ],
        );
        // Requires a module of a plugin whose scripts have run, from a plugin
        // that loads after it: the module ran once, in its owner's
        // environment.
        let second = plugin(
            tmp.path(),
            "second",
            json!({}),
            &[(
                "plugin/a.lua",
                r#"local m = require("first.mod")
rb.permissions.register_mode("order_" .. m.order, { label = "P", description = "d", default = "ask", rules = {} })"#,
            )],
        );
        let loaded = load(&set_of(vec![first, second]));
        assert!(
            entry_failures(&loaded.set).is_empty(),
            "{:?}",
            entry_failures(&loaded.set)
        );
        assert!(has_mode(&loaded, "order_ab"));
    }

    #[test]
    fn a_failing_script_ends_its_plugin_and_the_others_load() {
        let tmp = tempfile::tempdir().unwrap();
        let broken = plugin(
            tmp.path(),
            "broken",
            json!({}),
            &[
                ("plugin/a.lua", r#"error("boom")"#),
                (
                    "plugin/b.lua",
                    r#"rb.permissions.register_mode("after_boom", { label = "P", description = "d", default = "ask", rules = {} })"#,
                ),
            ],
        );
        let fine = plugin(
            tmp.path(),
            "fine",
            json!({}),
            &[(
                "plugin/a.lua",
                r#"rb.permissions.register_mode("fine", { label = "P", description = "d", default = "ask", rules = {} })"#,
            )],
        );
        let loaded = load(&set_of(vec![broken, fine]));
        let failures = entry_failures(&loaded.set);
        assert_eq!(failures.len(), 1, "{failures:?}");
        assert_eq!(failures[0].plugin, "broken");
        assert_eq!(failures[0].file, "plugin/a.lua");
        assert!(failures[0].message.contains("boom"), "{failures:?}");
        assert!(has_mode(&loaded, "fine"));
        assert!(!has_mode(&loaded, "after_boom"));
    }

    #[test]
    fn a_plugin_script_that_never_ends_is_stopped_by_the_load_budget() {
        let host = LuaHost::new()
            .unwrap()
            .with_load_budget(std::time::Duration::from_millis(100));
        let tmp = tempfile::tempdir().unwrap();
        let spin = plugin(
            tmp.path(),
            "spin",
            json!({}),
            &[("plugin/a.lua", "while true do end")],
        );
        let error = host.load_set(&set_of(vec![spin]).resolve()).unwrap_err();
        assert!(error.to_string().contains("budget"), "{error}");
    }
}
