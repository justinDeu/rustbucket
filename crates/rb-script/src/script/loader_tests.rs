//! The loader: init first, the spec, one environment, the project layer,
//! and what a failing plugin costs.

use super::LuaHost;
use super::loader::{LoadPlan, Loaded, ProjectPlan, TrustedInit, load};
use super::policy::load_policy;
use crate::plugins::ResolvedSet;
use crate::plugins::discover::Discovery;
use crate::testing::bundled_plugins;
use mlua::Value;
use rb_lua::PluginRoot;
use rb_lua::doc::VmKind;
use rb_schema::plugin::{PluginOrigin, Severity};
use serde_json::json;
use std::path::{Path, PathBuf};

fn write(dir: &Path, rel: &str, text: &str) {
    let path = dir.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn scratch() -> PathBuf {
    crate::testing::scratch_dir()
}

/// A user plugin `name`, on by default, with the given manifest keys and
/// files.
fn plugin(parent: &Path, name: &str, manifest: serde_json::Value, files: &[(&str, &str)]) {
    let mut manifest = manifest;
    if manifest.get("default_enabled").is_none() {
        manifest["default_enabled"] = json!(true);
    }
    write(&parent.join(name), "plugin.json", &manifest.to_string());
    for (rel, text) in files {
        write(&parent.join(name), rel, text);
    }
}

/// The bundled plugins and the user plugins under `plugins`.
fn discovery_with(plugins: &Path) -> Discovery {
    let mut candidates = bundled_plugins();
    candidates.extend(crate::plugins::scan(&PluginOrigin::User, 0, plugins));
    Discovery {
        now: "2026-10-05T12:00:00.000Z".to_string(),
        ..Discovery::of(candidates)
    }
}

/// The set of [`discovery_with`] with no spec.
fn set_with(plugins: &Path) -> ResolvedSet {
    discovery_with(plugins).resolve()
}

fn plan<'a>(kind: VmKind, discovery: &'a Discovery, init: Option<&'a Path>) -> LoadPlan<'a> {
    LoadPlan {
        kind,
        discovery,
        user_init: init,
        project: None,
        exec: rb_tools::exec::Exec::local(),
        skills: Default::default(),
        cwd: None,
        context: Default::default(),
    }
}

fn load_with_init(discovery: &Discovery, config: &Path, init: &str) -> Loaded {
    load_kind(VmKind::Session, discovery, config, init)
}

fn load_kind(kind: VmKind, discovery: &Discovery, config: &Path, init: &str) -> Loaded {
    write(config, "init.lua", init);
    let init = config.join("init.lua");
    load(&plan(kind, discovery, Some(&init))).expect("load")
}

fn global<T: mlua::FromLua>(host: &LuaHost, name: &str) -> T {
    host.lua().globals().get(name).expect(name)
}

/// A global of `plugin`'s scripts: they run in the plugin's own environment,
/// not in the VM's globals.
fn plugin_global<T: mlua::FromLua>(host: &LuaHost, plugin: &str, name: &str) -> T {
    rb_lua::env::env_of(host.lua(), &rb_lua::Owner::Plugin(plugin.to_string()))
        .expect("env")
        .expect("the plugin has an environment")
        .table()
        .get(name)
        .expect(name)
}

/// A plugin `logger` whose module `logger.log` every plugin and the user's
/// files share: a plugin's module runs once, in its environment, and another
/// plugin sees it read-only, so it writes through the module's own `add`.
fn logger(plugins: &Path) {
    plugin(
        plugins,
        "logger",
        json!({}),
        &[(
            "lua/logger/log.lua",
            r#"local M = { text = "" }
               function M.add(entry) M.text = M.text .. entry .. " " end
               return M"#,
        )],
    );
}

/// Lua that logs `entry`.
fn log(entry: &str) -> String {
    format!(r#"require("logger.log").add("{entry}")"#)
}

fn logged(loaded: &Loaded) -> String {
    loaded
        .host
        .lua()
        .load(r#"return require("logger.log").text"#)
        .eval()
        .unwrap()
}

fn messages(set: &ResolvedSet) -> Vec<String> {
    set.all_diagnostics()
        .into_iter()
        .map(|d| format!("{:?}: {}", d.plugin, d.message))
        .collect()
}

#[path = "../../../../tests/fixtures/quiet_terminal.rs"]
mod quiet_terminal;

#[path = "../../../../tests/fixtures/claude_code.rs"]
mod claude_code;

#[path = "../../../../tests/fixtures/opencode.rs"]
mod opencode;

#[test]
fn claude_code_acceptance_engine_hosts() {
    acceptance_engine_hosts(claude_code::copy_to);
}

#[test]
fn quiet_terminal_acceptance_engine_hosts() {
    acceptance_engine_hosts(quiet_terminal::copy_to);
}

fn acceptance_engine_hosts(copy_to: fn(&Path)) {
    let config = rb_testing::TestDir::new();
    copy_to(config.path());
    let discovery = discovery_with(&config.path().join("plugins"));
    let init = config.path().join("init.lua");
    for kind in [VmKind::Daemon, VmKind::Session] {
        let loaded = load(&plan(kind, &discovery, Some(&init))).unwrap();
        assert!(loaded.init_errors.is_empty(), "{:?}", loaded.init_errors);
        assert_eq!(
            loaded.set.error_count(),
            0,
            "{:?}",
            loaded.set.all_diagnostics()
        );
        let host = &loaded.host;
        assert_eq!(host.configured_tool_result_chars(1), 30000);
        assert_eq!(host.configured_continuations(0), 3);
        assert!(host.configured_dirs(vec!["not retained".into()]).is_empty());
        let spawn = host.configured_spawn(rb_schema::config::SpawnOptions {
            max_depth: 1,
            max_turns: 100,
            ..Default::default()
        });
        assert_eq!(spawn.max_depth, 2);
        let compaction = host.configured_compaction(Default::default());
        assert!(compaction.enabled);
        assert_eq!(compaction.threshold, 0.85);
        assert_eq!(compaction.keep_recent_tokens, 20000);
        let inject = host.configured_inject(Default::default());
        assert_eq!(inject.settings.max_note_chars, 4000);
        assert_eq!(inject.settings.max_call_chars, 16000);
        assert_eq!(inject.max_wakes_per_hour, 0);
        assert!(inject.wake_clients.is_empty());
        let mut settings = crate::config::Settings::default();
        host.model_patches().apply(&mut settings);
        assert_eq!(settings.max_retries, 2);
        assert_eq!(settings.stream_idle_timeout_secs, 300);
        assert!(!settings.models_fetch_enabled);
        let api = rb_lua::plugin_api::PluginApi::of(host.lua());
        let opts = api.opts("reminders").unwrap();
        assert_eq!(opts["date"], json!(true));
        assert_eq!(opts["files_max"], json!(5));
        assert!(loaded.set.get("reminders").unwrap().info.enabled);
    }
}

#[test]
fn opencode_acceptance_engine_hosts() {
    let config = rb_testing::TestDir::new();
    opencode::copy_to(config.path());
    let discovery = discovery_with(&config.path().join("plugins"));
    let init = config.path().join("init.lua");
    for kind in [VmKind::Daemon, VmKind::Session] {
        let loaded = load(&plan(kind, &discovery, Some(&init)))
            .expect("the OpenCode fixture loads in the engine hosts");
        assert!(loaded.init_errors.is_empty(), "{:?}", loaded.init_errors);
        if kind == VmKind::Session {
            let registry = loaded.host.registry();
            let registry = registry.lock().unwrap();
            let build = registry.mode("build").expect("real opt-in build mode");
            assert_eq!(
                build.default_effect,
                rb_tools::permissions::PermissionEffect::Ask
            );
            assert!(!build.standing_allows);
            assert!(build.rule_ids.contains(&"rule.ask-shell".to_string()));
            assert!(registry.mode("plan").is_ok());
            assert!(registry.mode("regular").is_ok());
        }
        assert_eq!(
            loaded.set.error_count(),
            0,
            "{:?}",
            loaded.set.all_diagnostics()
        );
    }
}

/// The modular starter config the user guide shows, file by file.
const STARTER: [(&str, &str); 4] = [
    (
        "init.lua",
        include_str!("../../../../tests/fixtures/starter/init.lua"),
    ),
    (
        "lua/config/options.lua",
        include_str!("../../../../tests/fixtures/starter/lua/config/options.lua"),
    ),
    (
        "lua/config/runtime.lua",
        include_str!("../../../../tests/fixtures/starter/lua/config/runtime.lua"),
    ),
    (
        "lua/plugins/git.lua",
        include_str!("../../../../tests/fixtures/starter/lua/plugins/git.lua"),
    ),
];

#[test]
fn the_documented_starter_loads_in_both_engine_hosts() {
    let config = scratch();
    for (path, source) in STARTER {
        write(&config, path, source);
    }
    let discovery = discovery_with(&scratch());
    let init = config.join("init.lua");
    for kind in [VmKind::Daemon, VmKind::Session] {
        let loaded = load(&plan(kind, &discovery, Some(&init))).expect("documented starter loads");
        assert!(loaded.init_errors.is_empty(), "{:?}", loaded.init_errors);
        assert_eq!(
            loaded.set.error_count(),
            0,
            "{:?}",
            loaded.set.all_diagnostics()
        );
    }
}

// Init first, as Neovim: the user's file, then each plugin's scripts and its
// setup with the final options, then the after files.
#[test]
fn the_order_is_init_then_each_plugins_scripts_and_setup_then_after_files() {
    let plugins = scratch();
    let config = scratch();
    logger(&plugins);
    for name in ["one", "two"] {
        plugin(
            &plugins,
            name,
            json!({
                "config": { "n": { "type": "integer", "default": 1 } },
                "depends": { "logger": "*" }
            }),
            &[
                (
                    "plugin/a.lua",
                    &format!(
                        r#"
                        {script}
                        rb.plugin.setup(function(opts)
                          {setup}
                          seen = opts.n
                          seen_now = rb.plugin.opts().n
                        end)
                        "#,
                        script = log(&format!("{name}-script")),
                        setup = log(&format!("{name}-setup")),
                    ),
                ),
                ("after/plugin/a.lua", &log(&format!("{name}-after"))),
            ],
        );
    }
    write(&config, "after/init.lua", &log("after-init"));
    let loaded = load_with_init(
        &discovery_with(&plugins),
        &config,
        r#"
        init_ran = true
        rb.plugins.setup({ spec = { { "one", opts = { n = 5 } }, { "two", opts = { n = 6 } } } })
        "#,
    );
    assert_eq!(
        logged(&loaded),
        "one-script one-setup two-script two-setup one-after two-after after-init "
    );
    // The plugins saw what init.lua set: it ran before them.
    assert_eq!(plugin_global::<i64>(&loaded.host, "one", "seen"), 5);
    assert_eq!(plugin_global::<i64>(&loaded.host, "two", "seen_now"), 6);
    assert!(global::<bool>(&loaded.host, "init_ran"));
    assert!(loaded.init_errors.is_empty(), "{:?}", loaded.init_errors);
    assert_eq!(loaded.loaded_paths.len(), 2, "{:?}", loaded.loaded_paths);
    assert_eq!(loaded.set.get("one").unwrap().info.opts, json!({ "n": 5 }));
    assert!(
        messages(&loaded.set)
            .iter()
            .all(|m| !m.contains("rb.plugin.opts")),
        "opts are final before any plugin code: no early-read warning"
    );
}

// The options a plugin's own scripts read while they load are final: the
// spec has been folded in before any of them runs.
#[test]
fn a_plugin_reads_its_final_options_while_it_loads() {
    let plugins = scratch();
    plugin(
        &plugins,
        "early",
        json!({ "config": { "n": { "type": "integer", "default": 1 } } }),
        &[("plugin/a.lua", "seen_early = rb.plugin.opts().n")],
    );
    let loaded = load_with_init(
        &discovery_with(&plugins),
        &scratch(),
        r#"rb.plugins.setup({ spec = { { "early", opts = { n = 7 } } } })"#,
    );
    assert_eq!(plugin_global::<i64>(&loaded.host, "early", "seen_early"), 7);
    assert_eq!(loaded.set.error_count(), 0, "{:?}", messages(&loaded.set));
}

#[test]
fn spec_opts_are_checked_against_the_manifest_and_an_unknown_plugin_is_named() {
    let plugins = scratch();
    plugin(
        &plugins,
        "opt",
        json!({ "config": { "n": { "type": "integer", "default": 1, "max": 9 } } }),
        &[(
            "plugin/a.lua",
            "rb.plugin.setup(function(opts) seen = opts.n end)",
        )],
    );
    let loaded = load_with_init(
        &discovery_with(&plugins),
        &scratch(),
        r#"rb.plugins.setup({ spec = {
             { "opt", opts = { n = 99, nope = true } },
             { "missing", opts = { n = 1 } },
           } })"#,
    );
    assert_eq!(
        plugin_global::<i64>(&loaded.host, "opt", "seen"),
        1,
        "the bad value falls back"
    );
    let messages = messages(&loaded.set);
    for expected in [
        "above the maximum 9",
        "declares no such option",
        "missing names a plugin that was not found",
    ] {
        assert!(
            messages.iter().any(|m| m.contains(expected)),
            "{expected}: {messages:?}"
        );
    }
}

#[test]
fn a_plugin_with_no_schema_gets_its_opts_as_given_and_functions_stay_out_of_the_info() {
    let plugins = scratch();
    plugin(
        &plugins,
        "bare",
        json!({}),
        &[(
            "plugin/a.lua",
            r#"rb.plugin.setup(function(opts)
                 setup_folder = opts.templates.folder
                 setup_id = opts.note_id_func("t")
                 setup_sub = opts.templates.substitutions.up("a")
                 setup_ws = opts.workspaces[1].path
               end)"#,
        )],
    );
    let loaded = load_with_init(
        &discovery_with(&plugins),
        &scratch(),
        r#"rb.plugins.setup({ spec = { { "bare", opts = {
             workspaces = { { name = "n", path = "/n" } },
             note_id_func = function(t) return "id-" .. t end,
             templates = { folder = "tpl", substitutions = { up = function(s) return s:upper() end } },
           } } } })"#,
    );
    assert!(loaded.init_errors.is_empty(), "{:?}", loaded.init_errors);
    assert_eq!(loaded.set.error_count(), 0, "{:?}", messages(&loaded.set));
    assert_eq!(
        plugin_global::<String>(&loaded.host, "bare", "setup_folder"),
        "tpl"
    );
    assert_eq!(
        plugin_global::<String>(&loaded.host, "bare", "setup_id"),
        "id-t"
    );
    assert_eq!(
        plugin_global::<String>(&loaded.host, "bare", "setup_sub"),
        "A"
    );
    assert_eq!(
        plugin_global::<String>(&loaded.host, "bare", "setup_ws"),
        "/n"
    );
    // What goes to the UI is JSON with no function in it, and says where the
    // functions are.
    let info = &loaded.set.get("bare").unwrap().info;
    let wire = serde_json::to_string(info).unwrap();
    assert!(!wire.contains("rb_fn"), "{wire}");
    assert_eq!(info.fn_opts, ["note_id_func", "templates.substitutions.up"]);
    assert_eq!(info.opts["templates"]["folder"], "tpl");
    assert_eq!(info.opts["workspaces"][0]["path"], "/n");
    assert!(info.opts.get("note_id_func").is_none());
}

#[test]
fn a_wrong_type_is_an_error_at_the_file_and_line_and_an_unknown_key_a_warning() {
    let plugins = scratch();
    plugin(
        &plugins,
        "typed",
        json!({ "config": {
            "n": { "type": "integer", "default": 1 },
            "cb": { "type": "function" }
        } }),
        &[(
            "plugin/a.lua",
            "rb.plugin.setup(function(opts) seen = opts.n; extra = opts.extra end)",
        )],
    );
    let loaded = load_with_init(
        &discovery_with(&plugins),
        &scratch(),
        "\n\nrb.plugins.setup({ spec = { { \"typed\", opts = { n = \"x\", cb = 3, extra = 8 } } } })",
    );
    assert_eq!(plugin_global::<i64>(&loaded.host, "typed", "seen"), 1);
    assert_eq!(plugin_global::<i64>(&loaded.host, "typed", "extra"), 8);
    let diagnostics = loaded.set.all_diagnostics();
    let find = |needle: &str| {
        diagnostics
            .iter()
            .find(|d| d.message.contains(needle))
            .unwrap_or_else(|| panic!("{needle}: {diagnostics:?}"))
    };
    for needle in ["option n", "option cb"] {
        let d = find(needle);
        assert_eq!(d.severity, rb_schema::plugin::Severity::Error);
        assert!(
            d.file.as_deref().is_some_and(|f| f.ends_with("init.lua")),
            "{:?}",
            d.file
        );
        assert_eq!(d.line, Some(3));
        assert_eq!(d.plugin.as_deref(), Some("typed"));
    }
    let warning = find("option extra");
    assert_eq!(warning.severity, rb_schema::plugin::Severity::Warning);
    assert_eq!(warning.line, Some(3));
}

#[test]
fn an_opts_function_edits_or_replaces_and_config_replaces_the_setup() {
    let plugins = scratch();
    plugin(
        &plugins,
        "edited",
        json!({ "config": {
            "n": { "type": "integer", "default": 1 },
            "name": { "type": "string" }
        } }),
        &[(
            "plugin/a.lua",
            "rb.plugin.setup(function(opts) setup_n = opts.n; setup_name = opts.name end)",
        )],
    );
    plugin(
        &plugins,
        "replaced",
        json!({ "config": { "n": { "type": "integer", "default": 1 } } }),
        &[(
            "plugin/a.lua",
            "rb.plugin.setup(function(opts) default_ran = opts.n end)",
        )],
    );
    let loaded = load_with_init(
        &discovery_with(&plugins),
        &scratch(),
        r#"
        rb.plugins.setup({ spec = {
          { "edited", opts = { n = 2 } },
          { "edited", opts = function(plugin, opts) opts.n = opts.n * 10; opts.name = plugin.name end },
          { "replaced", opts = { n = 4 }, config = function(plugin, opts)
              config_saw = opts.n
              config_plugin = plugin.name
              plugin.setup({ n = opts.n + 1 })
            end },
        } })
        "#,
    );
    assert!(loaded.init_errors.is_empty(), "{:?}", loaded.init_errors);
    assert_eq!(plugin_global::<i64>(&loaded.host, "edited", "setup_n"), 20);
    assert_eq!(
        plugin_global::<String>(&loaded.host, "edited", "setup_name"),
        "edited"
    );
    assert_eq!(global::<i64>(&loaded.host, "config_saw"), 4);
    assert_eq!(global::<String>(&loaded.host, "config_plugin"), "replaced");
    assert_eq!(
        plugin_global::<i64>(&loaded.host, "replaced", "default_ran"),
        5,
        "plugin.setup(opts) inside config runs the plugin's setup with those options"
    );
}

#[test]
fn a_config_without_plugin_setup_replaces_it_and_one_config_tests_its_vm() {
    let plugins = scratch();
    for name in ["skipped", "per-vm"] {
        plugin(
            &plugins,
            name,
            json!({}),
            &[
                (
                    "plugin/a.lua",
                    "rb.plugin.setup(function() setup_ran = true end)",
                ),
                (
                    "service/a.lua",
                    "rb.plugin.setup(function() setup_ran = true end)",
                ),
            ],
        );
    }
    let config = scratch();
    let init = r#"
        rb.plugins.setup({ spec = {
          { "skipped", config = function() end },
          { "per-vm", config = function(plugin, opts)
              if rb.vm.kind == "daemon" then daemon_config = true else plugin.setup(opts) end
            end },
        } })
    "#;
    let discovery = discovery_with(&plugins);
    let session = load_kind(VmKind::Session, &discovery, &config, init);
    assert!(
        plugin_global::<Option<bool>>(&session.host, "skipped", "setup_ran").is_none(),
        "config replaced the setup"
    );
    assert!(
        plugin_global::<bool>(&session.host, "per-vm", "setup_ran"),
        "a config with no session entry leaves the session's setup"
    );
    assert!(global::<Option<bool>>(&session.host, "daemon_config").is_none());
    let daemon = load_kind(VmKind::Daemon, &discovery, &config, init);
    assert!(global::<bool>(&daemon.host, "daemon_config"));
    assert!(plugin_global::<Option<bool>>(&daemon.host, "per-vm", "setup_ran").is_none());
}

#[test]
fn the_per_vm_config_table_is_a_load_error_naming_the_function() {
    let plugins = scratch();
    plugin(&plugins, "per-vm", json!({}), &[]);
    let discovery = discovery_with(&plugins);
    for kind in [VmKind::Session, VmKind::Daemon] {
        let loaded = load_kind(
            kind,
            &discovery,
            &scratch(),
            r#"rb.plugins.setup({ spec = { { "per-vm", config = { daemon = function() end } } } })"#,
        );
        let errors: Vec<&str> = loaded
            .init_errors
            .iter()
            .map(|e| e.message.as_str())
            .collect();
        assert!(
            errors
                .iter()
                .any(|e| e.contains("config is one function(plugin, opts)")
                    && e.contains("rb.vm.kind")),
            "{errors:?}"
        );
    }
}

#[test]
fn every_init_runs_before_any_plugin_loads() {
    let plugins = scratch();
    logger(&plugins);
    for name in ["a", "b"] {
        plugin(
            &plugins,
            name,
            json!({ "depends": { "logger": "*" } }),
            &[("plugin/a.lua", &log(&format!("{name}-script")))],
        );
    }
    let loaded = load_with_init(
        &discovery_with(&plugins),
        &scratch(),
        r#"
        local function init(plugin)
          require("logger.log").add(plugin.name .. "-init")
        end
        rb.plugins.setup({ spec = { { "a", init = init }, { "b", init = init } } })
        "#,
    );
    assert!(loaded.init_errors.is_empty(), "{:?}", loaded.init_errors);
    assert_eq!(logged(&loaded), "a-init b-init a-script b-script ");
}

// Turning a plugin off is free: no VM is built twice, and what depends on it
// goes with it.
#[test]
fn enabled_false_turns_off_a_plugin_and_its_dependents_without_a_rebuild() {
    let plugins = scratch();
    plugin(
        &plugins,
        "base",
        json!({}),
        &[(
            "plugin/a.lua",
            r#"rb.permissions.register_rule({ id = "base.rule", effect = "ask", when = { tool = "x" } })"#,
        )],
    );
    plugin(
        &plugins,
        "child",
        json!({ "depends": { "base": ">=0" } }),
        &[(
            "plugin/a.lua",
            r#"rb.permissions.register_rule({ id = "child.rule", effect = "ask", when = { tool = "y" } })"#,
        )],
    );
    plugin(
        &plugins,
        "other",
        json!({}),
        &[(
            "plugin/a.lua",
            r#"rb.permissions.register_rule({ id = "other.rule", effect = "ask", when = { tool = "z" } })"#,
        )],
    );
    let discovery = discovery_with(&plugins);
    let before = super::vms_built();
    let loaded = load_with_init(
        &discovery,
        &scratch(),
        r#"rb.plugins.setup({ spec = { { "base", enabled = false } } })"#,
    );
    assert_eq!(super::vms_built() - before, 1, "one VM, never a rebuild");
    let registry = loaded.host.registry();
    let locked = registry.lock().unwrap();
    assert!(locked.rule("base.rule").is_err());
    assert!(
        locked.rule("child.rule").is_err(),
        "and not what depends on it"
    );
    assert!(locked.rule("other.rule").is_ok());
    assert!(locked.mode("regular").is_ok());
    let base = loaded.set.get("base").unwrap();
    assert!(!base.info.enabled);
    assert!(
        base.info
            .disabled_reason
            .as_deref()
            .unwrap()
            .contains("`enabled`"),
        "{:?}",
        base.info.disabled_reason
    );
    assert!(
        loaded
            .set
            .get("child")
            .unwrap()
            .info
            .disabled_reason
            .as_deref()
            .unwrap()
            .contains("base")
    );
}

#[test]
fn a_spec_names_a_plugin_on_and_its_dependencies_load_first() {
    let plugins = scratch();
    logger(&plugins);
    for name in ["off", "dep", "aaa"] {
        plugin(
            &plugins,
            name,
            json!({ "default_enabled": false, "depends": { "logger": "*" } }),
            &[("plugin/a.lua", &log(name))],
        );
    }
    let loaded = load_with_init(
        &discovery_with(&plugins),
        &scratch(),
        r#"rb.plugins.setup({ spec = {
             { "aaa", dependencies = { "dep" } },
             { "off", cond = function(plugin) return plugin.name ~= "off" end },
           } })"#,
    );
    assert!(loaded.init_errors.is_empty(), "{:?}", loaded.init_errors);
    assert_eq!(
        logged(&loaded),
        "dep aaa ",
        "dep is on, and loads before aaa"
    );
    assert!(!loaded.set.get("off").unwrap().info.enabled);
}

// Last set wins, as in lazy.nvim: a layer decides only where its fragment
// says `enabled` or `cond`. Naming the plugin, or listing it as a
// dependency, leaves what a lower layer said.
#[test]
fn enabled_is_the_last_layer_that_says_so_and_naming_says_nothing() {
    let plugins = scratch();
    logger(&plugins);
    for name in ["x", "dep", "uses"] {
        plugin(
            &plugins,
            name,
            json!({ "depends": { "logger": "*" }, "config": { "n": { "type": "integer" } } }),
            &[("plugin/a.lua", &log(name))],
        );
    }
    let (project, store) = trusted_project(&[(
        ".rustbucket/init.lua",
        r#"rb.plugins.setup({ spec = {
             { "x", opts = { n = 2 } },
             { "uses", dependencies = { "dep" } },
           } })"#,
    )]);
    let config = scratch();
    write(
        &config,
        "init.lua",
        r#"rb.plugins.setup({ spec = { { "x", enabled = false }, { "dep", enabled = false } } })"#,
    );
    let user = config.join("init.lua");
    let discovery = discovery_with(&plugins);
    let mut plan = plan(VmKind::Session, &discovery, Some(&user));
    plan.project = Some(ProjectPlan::Assess {
        cwd: &project,
        trust: &store,
        run_trust: false,
    });
    let loaded = load(&plan).expect("load");
    assert!(loaded.init_errors.is_empty(), "{:?}", loaded.init_errors);
    let info = |name: &str| loaded.set.get(name).unwrap().info.clone();
    assert!(
        !info("x").enabled,
        "the project's opts leave the user's enabled = false"
    );
    assert!(
        !info("dep").enabled,
        "listing it as a dependency leaves it off"
    );
    assert!(info("uses").enabled, "the dependent loads without it");
    assert!(
        info("uses")
            .diagnostics
            .iter()
            .any(|d| d.severity == Severity::Warning && d.message.contains("dependency dep is off")),
        "{:?}",
        info("uses").diagnostics
    );
    assert_eq!(logged(&loaded), "uses ");
}

// A `plugin.setup()` called from a spec's `config` registers its handlers as
// the plugin's, not as the file the config came from.
#[test]
fn plugin_setup_from_a_config_registers_as_the_plugin() {
    let plugins = scratch();
    plugin(
        &plugins,
        "speaker",
        json!({}),
        &[(
            "plugin/a.lua",
            r#"rb.plugin.setup(function() rb.on("session.start", function() end) end)"#,
        )],
    );
    let loaded = load_with_init(
        &discovery_with(&plugins),
        &scratch(),
        r#"rb.plugins.setup({ spec = { { "speaker", config = function(plugin)
             plugin.setup()
             rb.on("turn.start", function() end)
           end } } })"#,
    );
    let owners: String = loaded
        .host
        .lua()
        .load(
            r#"
            local out = {}
            for _, row in ipairs(rb.hooks.list()) do
              if row.event == "session.start" or row.event == "turn.start" then
                if row.owner == "plugin:speaker" or row.owner == "user" then
                  out[#out + 1] = row.event .. " " .. row.owner
                end
              end
            end
            table.sort(out)
            return table.concat(out, ", ")
            "#,
        )
        .eval()
        .unwrap();
    assert_eq!(owners, "session.start plugin:speaker, turn.start user");
}

// Each layer's `import` reads its own config: a project's `plugins.git` is
// never the user's module of that name.
#[test]
fn the_user_and_the_project_import_modules_of_one_name_each_from_its_own_root() {
    let (project, store) = trusted_project(&[
        (".rustbucket/init.lua", r#"rb.plugins.setup("plugins")"#),
        (".rustbucket/lua/plugins/a.lua", r#"return { "beta" }"#),
    ]);
    let config = scratch();
    write(&config, "init.lua", r#"rb.plugins.setup("plugins")"#);
    write(&config, "lua/plugins/a.lua", r#"return { "alpha" }"#);
    let user = config.join("init.lua");
    let discovery = discovery_with(&scratch());
    let mut plan = plan(VmKind::Session, &discovery, Some(&user));
    plan.project = Some(ProjectPlan::Assess {
        cwd: &project,
        trust: &store,
        run_trust: false,
    });
    let loaded = load(&plan).expect("load");
    assert!(loaded.init_errors.is_empty(), "{:?}", loaded.init_errors);
    let fragments = rb_lua::plugin_spec::SpecApi::of(loaded.host.lua()).fragments();
    let by_layer: Vec<(rb_lua::plugin_spec::SpecLayer, &str)> = fragments
        .iter()
        .map(|f| (f.layer, f.name.as_str()))
        .collect();
    assert_eq!(
        by_layer,
        [
            (rb_lua::plugin_spec::SpecLayer::User, "alpha"),
            (rb_lua::plugin_spec::SpecLayer::Project, "beta"),
        ]
    );
}

#[test]
fn spec_keys_replace_the_manifest_keys_and_false_drops_them() {
    let plugins = scratch();
    let keys =
        json!([{ "mode": "normal", "key": "<C-g>", "action": "x.status", "desc": "Status" }]);
    for name in ["kept", "replaced", "dropped"] {
        plugin(
            &plugins,
            name,
            json!({ "keys": keys, "actions": ["x.status"] }),
            &[],
        );
    }
    let loaded = load_with_init(
        &discovery_with(&plugins),
        &scratch(),
        r#"rb.plugins.setup({ spec = {
             "kept",
             { "replaced", keys = { { "<C-x>", "/status", desc = "mine" } } },
             { "dropped", keys = false },
           } })"#,
    );
    let info = |name: &str| loaded.set.get(name).unwrap().info.clone();
    assert_eq!(info("kept").keys.len(), 1);
    assert_eq!(info("kept").actions, ["x.status"]);
    assert!(info("kept").spec_keys.is_none());
    let replaced = info("replaced").spec_keys.unwrap();
    assert_eq!(replaced.len(), 1);
    assert_eq!(
        (replaced[0].key.as_str(), replaced[0].action.as_str()),
        ("<C-x>", "/status")
    );
    assert_eq!(replaced[0].layer.as_deref(), Some("user"));
    assert_eq!(info("dropped").spec_keys, Some(Vec::new()));
}

#[test]
fn a_spec_error_costs_the_file_where_it_stops_and_the_old_forms_name_their_replacement() {
    let config = scratch();
    for (source, expected) in [
        (
            r#"rb.plugins.setup({ spec = { { "git", event = "x" } } })"#,
            "does not lazy-load",
        ),
        (
            "rb.opt.plugins = { engine = { disable = { 'git' } } }",
            "rb.plugins.setup",
        ),
        ("rb.plugin.configure('git', {})", "opts = { ... }"),
        ("rb.plugin.disable('git')", "enabled = false"),
        ("rb.config.on('session', function() end)", "rb.vm.kind"),
        (
            r#"rb.plugins.setup({ spec = { { "todo", enabled = false }, "git" } })"#,
            "todo is part of the runtime: set rb.opt.todo.enabled = false",
        ),
    ] {
        let loaded = load_with_init(&discovery_with(&scratch()), &config, source);
        assert_eq!(loaded.init_errors.len(), 1, "{source}");
        assert!(
            loaded.init_errors[0].message.contains(expected),
            "{source}: {}",
            loaded.init_errors[0].message
        );
        assert!(
            loaded.set.get("todo").unwrap().info.enabled,
            "the load goes on with the defaults"
        );
    }
}

#[test]
fn a_runtime_component_named_in_the_spec_is_an_error_and_the_rest_of_the_spec_stands() {
    for kind in [VmKind::Session, VmKind::Daemon] {
        let loaded = load_kind(
            kind,
            &discovery_with(&scratch()),
            &scratch(),
            r#"rb.plugins.setup({ spec = { { "todo", enabled = false }, "git" } })
               after_spec = true"#,
        );
        let errors: Vec<&str> = loaded
            .init_errors
            .iter()
            .map(|e| e.message.as_str())
            .collect();
        assert_eq!(
            errors,
            ["rb.plugins.setup: todo is part of the runtime: set rb.opt.todo.enabled = false"]
        );
        assert!(loaded.set.get("todo").unwrap().info.enabled);
        assert!(loaded.set.get("git").unwrap().info.enabled, "git is named");
        assert!(
            global::<bool>(&loaded.host, "after_spec"),
            "the file goes on"
        );
    }
}

/// A user's plugin named like a runtime component replaces it with no
/// manifest flag: it is on, as the component was, `rb.opt.<name>.enabled`
/// turns it off, and a spec may name it.
#[test]
fn a_user_plugin_named_like_a_component_replaces_it_and_a_spec_may_name_it() {
    let plugins = scratch();
    let dir = plugins.join("todo");
    write(&dir, "plugin.json", r#"{ "name": "todo" }"#);
    write(&dir, "plugin/a.lua", "mine = true");
    for kind in [VmKind::Session, VmKind::Daemon] {
        let loaded = load_kind(kind, &discovery_with(&plugins), &scratch(), "");
        assert!(loaded.init_errors.is_empty(), "{:?}", loaded.init_errors);
        let info = &loaded.set.get("todo").expect("listed").info;
        assert!(info.enabled, "{:?}", info.disabled_reason);
        assert_eq!(info.origin, PluginOrigin::User);
        if kind == VmKind::Session {
            assert!(plugin_global::<bool>(&loaded.host, "todo", "mine"));
        }

        let loaded = load_kind(
            kind,
            &discovery_with(&plugins),
            &scratch(),
            r#"rb.plugins.setup({ spec = { { "todo", config = function(plugin, opts)
                 configured = opts.tool
               end } } })"#,
        );
        assert!(loaded.init_errors.is_empty(), "{:?}", loaded.init_errors);
        assert!(loaded.set.get("todo").unwrap().info.enabled);
        assert!(
            global::<bool>(&loaded.host, "configured"),
            "rb.opt.todo reaches it"
        );

        let loaded = load_kind(
            kind,
            &discovery_with(&plugins),
            &scratch(),
            "rb.opt.todo.enabled = false",
        );
        let info = &loaded.set.get("todo").unwrap().info;
        assert!(!info.enabled);
        assert_eq!(info.origin, PluginOrigin::User);
    }
}

/// A plugin owns its top-level module: one that provides a runtime `rb.*`
/// module is warned about. The user's own override is not.
#[test]
fn a_plugin_module_that_shadows_a_runtime_one_is_a_warning_and_a_user_override_is_not() {
    let plugins = scratch();
    plugin(
        &plugins,
        "mine",
        json!({}),
        &[
            ("lua/rb/todo/list.lua", "return {}"),
            ("lua/mine/own.lua", "return {}"),
        ],
    );
    let config = scratch();
    write(&config, "lua/rb/agents/catalog.lua", "return {}");
    let loaded = load_with_init(&discovery_with(&plugins), &config, "");
    let warnings: Vec<&str> = loaded
        .set
        .all_diagnostics()
        .into_iter()
        .filter(|d| d.severity == Severity::Warning && d.message.contains("shadows the runtime"))
        .map(|d| d.message.as_str())
        .collect();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0].contains("\"rb.todo.list\"") && warnings[0].contains("plugin mine"),
        "{}",
        warnings[0]
    );
}

/// A plugin of a component's name whose manifest does not read replaces
/// nothing: the runtime's copy wins, and a spec entry of the name is the
/// runtime error, not attached to the component.
#[test]
fn a_broken_plugin_named_like_a_component_leaves_the_spec_error() {
    let plugins = scratch();
    write(&plugins.join("todo"), "plugin.json", "{ not json");
    for kind in [VmKind::Session, VmKind::Daemon] {
        let loaded = load_kind(
            kind,
            &discovery_with(&plugins),
            &scratch(),
            r#"rb.plugins.setup({ spec = { { "todo", config = function() configured = true end } } })"#,
        );
        let errors: Vec<&str> = loaded
            .init_errors
            .iter()
            .map(|e| e.message.as_str())
            .collect();
        assert_eq!(
            errors,
            ["rb.plugins.setup: todo is part of the runtime: set rb.opt.todo.enabled = false"]
        );
        let todo = &loaded.set.get("todo").unwrap().info;
        assert!(todo.enabled);
        assert_eq!(todo.origin, PluginOrigin::Runtime);
        assert!(
            loaded
                .host
                .lua()
                .globals()
                .get::<Value>("configured")
                .unwrap()
                .is_nil(),
            "the entry did not reach the runtime's todo"
        );
    }
}

#[test]
fn ui_default_in_a_spec_names_rb_opt_ui() {
    let loaded = load_with_init(
        &discovery_with(&scratch()),
        &scratch(),
        r#"rb.plugins.setup({ spec = { "ui-default" } })"#,
    );
    let errors: Vec<&str> = loaded
        .init_errors
        .iter()
        .map(|e| e.message.as_str())
        .collect();
    assert_eq!(
        errors,
        ["rb.plugins.setup: ui-default is the runtime's ui: configure it with rb.opt.ui"]
    );
}

#[test]
fn the_old_marker_is_a_comment_with_an_info_line() {
    let loaded = load_with_init(
        &discovery_with(&scratch()),
        &scratch(),
        "-- rustbucket:config=1\nmarked = true",
    );
    assert!(
        global::<bool>(&loaded.host, "marked"),
        "the file ran as code"
    );
    let note = loaded
        .set
        .all_diagnostics()
        .into_iter()
        .find(|d| d.message.contains("rustbucket:config=1"))
        .cloned()
        .expect("an info line");
    assert_eq!(note.severity, Severity::Info);
}

#[test]
fn setup_after_init_is_refused() {
    let config = scratch();
    write(
        &config,
        "after/init.lua",
        r#"rb.plugins.setup({ spec = { "git" } })"#,
    );
    let loaded = load_with_init(&discovery_with(&scratch()), &config, "");
    assert_eq!(loaded.init_errors.len(), 1, "{:?}", loaded.init_errors);
    assert!(
        loaded.init_errors[0]
            .message
            .contains("while the file loads"),
        "{}",
        loaded.init_errors[0].message
    );
}

// One environment: an effect raises at the top level of a file and in a
// setup, in every VM, so a load has no side effects.
#[test]
fn effects_raise_while_the_files_load_in_every_vm() {
    let config = scratch();
    let target = config.join("written");
    for kind in [VmKind::Session, VmKind::Daemon] {
        for call in [
            format!("rb.fs.write({:?}, 'x')", target.display().to_string()),
            format!("rb.fs.append({:?}, 'x')", target.display().to_string()),
            "rb.store.set('k', 1)".to_string(),
            "rb.process.run({ cmd = { 'true' } })".to_string(),
            "rb.http.get('https://example.invalid/')".to_string(),
            "rb.notify({ text = 'hello' })".to_string(),
            "rb.model.complete({ prompt = 'x' })".to_string(),
            "rb.ask({ title = 'x', options = { { id = 'a', label = 'A' } }, default = 'a' })"
                .to_string(),
        ] {
            let loaded = load_kind(kind, &discovery_with(&scratch()), &config, &call);
            assert_eq!(loaded.init_errors.len(), 1, "{kind:?} {call}");
            assert!(
                loaded.init_errors[0].message.contains("runs in a callback"),
                "{kind:?} {call}: {}",
                loaded.init_errors[0].message
            );
        }
        assert!(!target.exists());
    }
}

// One init.lua serves every VM: what another VM owns is there and does
// nothing.
#[test]
fn another_vms_namespace_takes_calls_and_drops_them() {
    let source = r#"
        local fired = false
        rb.ui.keymap.set("insert", "<C-x>", function() fired = true end, { desc = "x" })
        rb.ui.statusline:insert("left", "clock")
        rb.dictation.setup({ model = "x" })
        rb.on("daemon.start", function() fired = true end)
        rb.on("session.start", function() end)
        ran = not fired
    "#;
    for kind in [VmKind::Session, VmKind::Daemon] {
        let loaded = load_kind(kind, &discovery_with(&scratch()), &scratch(), source);
        assert!(
            loaded.init_errors.is_empty(),
            "{kind:?}: {:?}",
            loaded.init_errors
        );
        assert!(global::<bool>(&loaded.host, "ran"));
        let calls = rb_lua::inert::InertCalls::of(loaded.host.lua()).list();
        let paths: Vec<&str> = calls.iter().map(|c| c.path.as_str()).collect();
        assert_eq!(
            paths,
            [
                "rb.ui.keymap.set",
                "rb.ui.statusline.insert",
                "rb.dictation.setup"
            ],
            "{kind:?}"
        );
        assert!(calls.iter().all(|c| c.owner == "user"));
    }
}

#[test]
fn a_session_vm_takes_the_daemon_vms_namespaces_and_drops_them() {
    let loaded = load_with_init(
        &discovery_with(&scratch()),
        &scratch(),
        "for _ in pairs(rb.sessions.list()) do error('nothing') end\nran = true",
    );
    assert!(loaded.init_errors.is_empty(), "{:?}", loaded.init_errors);
    assert!(global::<bool>(&loaded.host, "ran"));
    let calls = rb_lua::inert::InertCalls::of(loaded.host.lua()).list();
    assert_eq!(calls[0].path, "rb.sessions.list");
    assert_eq!(calls[0].vm, "daemon");
}

// Each VM evaluates init.lua once: the spec, the claims and the options come
// from the one evaluation.
#[test]
fn each_vm_evaluates_init_lua_once() {
    let config = scratch();
    write(
        &config,
        "lua/count.lua",
        "count = (count or 0) + 1; return {}",
    );
    for kind in [VmKind::Session, VmKind::Daemon] {
        let loaded = load_kind(
            kind,
            &discovery_with(&scratch()),
            &config,
            r#"
            evaluations = (evaluations or 0) + 1
            require("count")
            rb.opt.tools = { max_result_chars = 1234 }
            rb.plugins.setup({ spec = { "git" } })
            "#,
        );
        assert_eq!(global::<i64>(&loaded.host, "evaluations"), 1, "{kind:?}");
        assert_eq!(global::<i64>(&loaded.host, "count"), 1, "{kind:?}");
        assert_eq!(loaded.host.configured_tool_result_chars(0), 1234);
    }
}

#[tokio::test]
async fn only_approved_lua_hooks_can_continue_a_turn() {
    let plugins = scratch();
    for name in ["approved", "pending"] {
        plugin(
            &plugins,
            name,
            json!({ "grants": { "turn_continue": true } }),
            &[(
                "plugin/hook.lua",
                &format!(
                    r#"
                rb.plugin.setup(function()
                  rb.on("turn.complete", function()
                    return {{ ["continue"] = "{name}", if_idle = true }}
                  end)
                end)
            "#
                ),
            )],
        );
    }
    let mut discovery = discovery_with(&plugins);
    discovery
        .approvals
        .push(crate::plugins::GrantApproval::for_run("approved:turn_continue").unwrap());
    let loaded = load_with_init(&discovery, &scratch(), "");
    let answers = loaded
        .host
        .fire(
            rb_schema::hook::HookEvent::TurnComplete,
            json!({"session_id":"s", "stop_reason":"end_turn"}),
        )
        .await
        .unwrap();
    let replies: Vec<_> = answers
        .iter()
        .filter(|value| value["if_idle"] == true)
        .collect();
    assert_eq!(replies.len(), 2, "{answers:?}");
    let allowed: Vec<_> = replies
        .iter()
        .filter_map(|value| value["continue"].as_str())
        .collect();
    assert_eq!(allowed, ["approved"]);
}

#[test]
fn claims_and_prompt_owner_come_from_the_real_evaluation() {
    let plugins = scratch();
    for name in ["a", "b"] {
        plugin(
            &plugins,
            name,
            json!({ "grants": { "tool_replace": ["web_fetch"] } }),
            &[(
                "plugin/tool.lua",
                &format!(
                    "rb.tools.register({{name='web_fetch', replace=true, description='d', input_schema={{type='object'}}, run=function() return 'tool {name}' end}})"
                ),
            )],
        );
    }
    let mut discovery = discovery_with(&plugins);
    for name in ["a", "b"] {
        discovery.approvals.push(
            crate::plugins::GrantApproval::for_run(&format!("{name}:tool_replace:web_fetch"))
                .unwrap(),
        );
    }
    let config = scratch();
    write(
        &config,
        "lua/selection.lua",
        "rb.opt.claims = { ['tool_replace:web_fetch'] = 'b' }",
    );
    let loaded = load_with_init(&discovery, &config, "require('selection')");
    use rb_schema::plugin::GrantStatus;
    let state = |name: &str| loaded.set.get(name).unwrap().info.grants[0].state;
    assert_eq!(state("b"), GrantStatus::Approved);
    assert_eq!(state("a"), GrantStatus::Refused);
    assert_eq!(
        loaded.set.config_claims["tool_replace:web_fetch"].0, "b",
        "{:?}",
        loaded.set.config_claims
    );
    write(
        &config,
        "lua/selection.lua",
        "rb.opt.claims = { ['tool_replace:web_fetch'] = 'missing' }",
    );
    write(&config, "init.lua", "require('selection')");
    let init = config.join("init.lua");
    let loaded = load(&plan(VmKind::Session, &discovery, Some(&init)))
        .expect("a claim for a plugin that does not hold it never refuses the build");
    assert_eq!(loaded.init_errors.len(), 1, "{:?}", loaded.init_errors);
    let error = &loaded.init_errors[0];
    assert!(
        error.path.contains("selection.lua:1"),
        "the file and line that set it: {}",
        error.path
    );
    assert!(
        error.message.contains("does not hold that claim"),
        "{error:?}"
    );
    assert!(
        loaded.set.config_claims.is_empty(),
        "the claim is dropped: {:?}",
        loaded.set.config_claims
    );
}

#[test]
fn user_code_that_patches_runtime_registrations_runs_in_init_or_after() {
    let config = scratch();
    write(
        &config,
        "after/init.lua",
        r#"
        local allow = rb.permissions.get_mode("dangerous")
        allow:deny({
          id = "deny-git-push-force",
          when = { command = { program = "git", args = { "push", "--force" } } },
        })
        "#,
    );
    let loaded = load_with_init(
        &discovery_with(&scratch()),
        &config,
        // The runtime is not in the spec: the patch waits for the agents
        // component and applies once it has registered.
        r#"rb.agents.patch("explore", { model = { max_tokens = 16384 } })"#,
    );
    assert!(loaded.init_errors.is_empty(), "{:?}", loaded.init_errors);
    assert_eq!(loaded.set.error_count(), 0, "{:?}", messages(&loaded.set));
    let registry = loaded.host.registry();
    assert!(
        registry
            .lock()
            .unwrap()
            .mode("dangerous")
            .unwrap()
            .rule_ids
            .contains(&"deny-git-push-force".to_string())
    );
    let agents = loaded.host.agents_registry();
    assert_eq!(
        agents
            .lock()
            .unwrap()
            .get_agent("explore")
            .unwrap()
            .model
            .max_tokens,
        Some(16384)
    );
}

#[test]
fn a_user_spec_dir_is_a_plugin_root() {
    let dev = scratch().join("my-dev");
    write(
        &dev,
        "plugin.json",
        r#"{ "name": "my-dev", "default_enabled": false }"#,
    );
    write(&dev, "plugin/a.lua", "loaded_from_dir = true");
    let loaded = load_with_init(
        &discovery_with(&scratch()),
        &scratch(),
        &format!(
            "rb.plugins.setup({{ spec = {{ {{ dir = {:?} }} }} }})",
            dev.display().to_string()
        ),
    );
    let info = &loaded.set.get("my-dev").expect("listed").info;
    assert!(info.enabled, "{:?}", info.disabled_reason);
    assert!(plugin_global::<bool>(
        &loaded.host,
        "my-dev",
        "loaded_from_dir"
    ));
}

/// A function an init file defines is the user's or the project's when the
/// host calls it later, under a root of its own.
#[test]
fn a_function_of_an_init_file_called_later_is_the_users_or_the_projects() {
    let config = scratch();
    let project = scratch();
    let discovery = discovery_with(&scratch());
    let user = config.join("init.lua");
    write(
        &config,
        "init.lua",
        "function later_user() return whoami() end",
    );
    let init = project.join(".rustbucket/init.lua");
    let approved = std::sync::Arc::new(std::collections::BTreeMap::new());
    let mut with_project = plan(VmKind::Session, &discovery, Some(&user));
    with_project.project = Some(ProjectPlan::Trusted(TrustedInit {
        path: &init,
        source: "function later_project() return whoami() end",
        approved: &approved,
    }));
    let loaded = load(&with_project).expect("load");
    assert!(loaded.init_errors.is_empty(), "{:?}", loaded.init_errors);
    let lua = loaded.host.lua();
    let whoami = lua
        .create_function(|lua, ()| Ok(rb_lua::attribution::effective(lua).owner.key()))
        .unwrap();
    lua.globals().set("whoami", whoami).unwrap();
    for (function, owner) in [("later_user", "user"), ("later_project", "project")] {
        let later: mlua::Function = lua.globals().get(function).expect(function);
        let who = rb_lua::attribution::with_root(lua, rb_lua::Root::host("callback"), || {
            later.call::<String>(())
        })
        .unwrap();
        assert_eq!(who, owner, "{function}");
    }
}

// The project's `init.lua` runs from the text the trust check hashed, and
// `after/init.lua` beside it runs only because the project was passed as
// trusted. With no trusted project neither runs and `.rustbucket` is no require root.
#[test]
fn the_project_files_run_only_when_the_plan_holds_a_trusted_init() {
    let config = scratch();
    let project = scratch();
    write(&project, ".rustbucket/init.lua", "ran_disk_init = true");
    write(&project, ".rustbucket/after/init.lua", "ran_after = true");
    write(&project, ".rustbucket/lua/planted.lua", "return true");
    let discovery = discovery_with(&scratch());
    let user = config.join("init.lua");
    write(&config, "init.lua", "planted = pcall(require, 'planted')");

    let off = load(&plan(VmKind::Session, &discovery, Some(&user))).expect("load");
    assert!(
        !global::<bool>(&off.host, "planted"),
        "an untrusted .rustbucket is no root"
    );
    assert!(
        off.host
            .lua()
            .globals()
            .get::<Value>("ran_after")
            .unwrap()
            .is_nil(),
        "after/init.lua ran with no trusted init"
    );

    let init = project.join(".rustbucket/init.lua");
    let approved = std::sync::Arc::new(std::collections::BTreeMap::from([
        (
            project.join(".rustbucket/after/init.lua"),
            b"ran_after = true".to_vec(),
        ),
        (
            project.join(".rustbucket/lua/planted.lua"),
            b"return true".to_vec(),
        ),
    ]));
    let mut with_project = plan(VmKind::Session, &discovery, Some(&user));
    with_project.project = Some(ProjectPlan::Trusted(TrustedInit {
        path: &init,
        source: "ran_hashed_text = pcall(require, 'planted')",
        approved: &approved,
    }));
    let on = load(&with_project).expect("load");
    assert!(global::<bool>(&on.host, "ran_after"));
    assert!(
        global::<bool>(&on.host, "ran_hashed_text"),
        "the project's modules resolve"
    );
    assert!(
        on.host
            .lua()
            .globals()
            .get::<Value>("ran_disk_init")
            .unwrap()
            .is_nil(),
        "the loader read the file again instead of running what was hashed"
    );
}

/// A trusted project in a git repository with `files`, and the store that
/// trusts it as it is now.
fn trusted_project(files: &[(&str, &str)]) -> (PathBuf, crate::config::trust::TrustStore) {
    let project = std::fs::canonicalize(scratch()).unwrap();
    git(&project, &["init", "-q"]);
    for (rel, text) in files {
        write(&project, rel, text);
    }
    let store = crate::config::trust::TrustStore::at(scratch().join("state.json"));
    crate::plugins::WorkspaceTrust::assess(&project, &store, false, &[], &[])
        .record(&store, "now")
        .unwrap();
    (project, store)
}

fn git(dir: &Path, args: &[&str]) {
    let status = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .status()
        .expect("git");
    assert!(status.success(), "git {args:?}");
}

fn load_in_project(project: &Path, store: &crate::config::trust::TrustStore, init: &str) -> Loaded {
    let config = scratch();
    write(&config, "init.lua", init);
    let user = config.join("init.lua");
    let discovery = discovery_with(&scratch());
    let mut plan = plan(VmKind::Session, &discovery, Some(&user));
    plan.project = Some(ProjectPlan::Assess {
        cwd: project,
        trust: store,
        run_trust: false,
    });
    plan.cwd = Some(project);
    load(&plan).expect("load")
}

// The project layer gets the full API, from the bytes trust hashed: an edit
// after the user trusted it does not run, and its modules are the hashed ones.
#[test]
fn a_trusted_project_runs_its_hashed_bytes_with_the_full_api() {
    let (project, store) = trusted_project(&[
        (
            ".rustbucket/init.lua",
            r#"
            local n = require("settings")
            rb.opt.tools = { max_result_chars = n }
            rb.opt.reminders.files_max = 3
            rb.ui.keymap.set("insert", "<C-p>", "project.thing")
            project_ran = true
            "#,
        ),
        (".rustbucket/lua/settings.lua", "return 17"),
    ]);
    write(
        &project,
        ".rustbucket/lua/settings.lua",
        "error('UNAPPROVED')",
    );
    let loaded = load_in_project(&project, &store, "");
    // The edit changed the hash: the project does not run until trusted again.
    assert!(
        loaded
            .host
            .lua()
            .globals()
            .get::<Value>("project_ran")
            .unwrap()
            .is_nil()
    );
    assert_eq!(loaded.trust.state(), crate::plugins::TrustState::Changed);

    let (project, store) = trusted_project(&[
        (
            ".rustbucket/init.lua",
            r#"
            rb.opt.tools = { max_result_chars = require("settings") }
            rb.opt.reminders.files_max = 3
            project_ran = true
            "#,
        ),
        (".rustbucket/lua/settings.lua", "return 17"),
    ]);
    let loaded = load_in_project(
        &project,
        &store,
        "rb.opt.reminders = { files_max = 9, date = true }",
    );
    assert!(loaded.init_errors.is_empty(), "{:?}", loaded.init_errors);
    assert!(global::<bool>(&loaded.host, "project_ran"));
    assert!(loaded.trust.allows());
    assert_eq!(loaded.host.configured_tool_result_chars(0), 17);
    let opts = rb_lua::plugin_api::PluginApi::of(loaded.host.lua())
        .opts("reminders")
        .unwrap();
    assert_eq!(
        opts["files_max"],
        json!(3),
        "the project's rb.opt applies last"
    );
    assert_eq!(opts["date"], json!(true), "over the user's");
}

fn ran(loaded: &Loaded, name: &str) -> bool {
    loaded
        .host
        .lua()
        .globals()
        .get::<Option<bool>>(name)
        .unwrap()
        .unwrap_or(false)
}

/// An untrusted project runs nothing, `init.local.lua` included, and git is
/// asked nothing about it. Trusted, an untracked `init.local.lua` runs as it
/// is on disk, out of the hash; a tracked one is in the hash, so an edit is
/// a change to trust again.
#[test]
fn init_local_lua_runs_only_in_a_trusted_project_and_is_hashed_when_tracked() {
    use crate::plugins::{TrustState, WorkspaceTrust};
    let project = std::fs::canonicalize(scratch()).unwrap();
    git(&project, &["init", "-q"]);
    write(&project, ".rustbucket/init.lua", "shared_ran = true");
    write(&project, ".rustbucket/lua/helper.lua", "return true");
    let local = |text: &str| write(&project, ".rustbucket/init.local.lua", text);
    local("local_ran = true; helper_seen = pcall(require, 'helper')");
    let store = crate::config::trust::TrustStore::at(scratch().join("state.json"));
    let assess = || WorkspaceTrust::assess(&project, &store, false, &[], &[]);

    let untrusted = load_in_project(&project, &store, "");
    assert!(!ran(&untrusted, "local_ran") && !ran(&untrusted, "shared_ran"));
    assert!(
        untrusted
            .trust
            .items()
            .contains(&".rustbucket/init.local.lua".to_string()),
        "the trust prompt lists it: {:?}",
        untrusted.trust.items()
    );
    assert!(
        untrusted.trust.ui_config().is_none(),
        "the UI gets none of it"
    );

    assess().record(&store, "now").unwrap();
    let trusted = load_in_project(&project, &store, "");
    assert!(ran(&trusted, "shared_ran") && ran(&trusted, "local_ran"));
    assert!(ran(&trusted, "helper_seen"));
    let ui = trusted.trust.ui_config().expect("a project config");
    assert!(
        ui.files.contains_key(
            &project
                .join(".rustbucket/init.local.lua")
                .display()
                .to_string()
        )
    );

    // Untracked: the owner's own, edited freely.
    local("edited = true");
    let edited = load_in_project(&project, &store, "");
    assert_eq!(edited.trust.state(), TrustState::Trusted);
    assert!(ran(&edited, "edited"));

    // Tracked: it came with the repository and must be in the hash.
    git(&project, &["add", "-f", ".rustbucket/init.local.lua"]);
    let tracked = load_in_project(&project, &store, "");
    assert_eq!(tracked.trust.state(), TrustState::Changed);
    assert!(!ran(&tracked, "edited") && !ran(&tracked, "shared_ran"));
    assess().record(&store, "now").unwrap();
    assert!(ran(&load_in_project(&project, &store, ""), "edited"));
    local("edited_again = true");
    let changed = load_in_project(&project, &store, "");
    assert_eq!(changed.trust.state(), TrustState::Changed);
    assert!(!ran(&changed, "edited_again"));
}

/// The nearest work tree above `.rustbucket/` answers whether git tracks
/// `init.local.lua`, so a package of a bigger repository has its own
/// untracked file. Where git cannot answer (no work tree, a bare
/// repository), the file counts as tracked and is hashed.
#[test]
fn init_local_lua_answers_to_the_nearest_work_tree_and_no_answer_counts_as_tracked() {
    use crate::plugins::{TrustState, WorkspaceTrust};
    let repo = std::fs::canonicalize(scratch()).unwrap();
    git(&repo, &["init", "-q"]);
    let project = repo.join("pkg");
    write(&project, ".rustbucket/init.local.lua", "first = true");
    let store = crate::config::trust::TrustStore::at(scratch().join("state.json"));
    let record = |project: &Path| {
        WorkspaceTrust::assess(project, &store, false, &[], &[])
            .record(&store, "now")
            .unwrap();
    };
    record(&project);
    assert!(ran(&load_in_project(&project, &store, ""), "first"));
    write(&project, ".rustbucket/init.local.lua", "second = true");
    let edited = load_in_project(&project, &store, "");
    assert_eq!(edited.trust.state(), TrustState::Trusted);
    assert!(
        ran(&edited, "second"),
        "untracked in the enclosing repository"
    );
    git(&repo, &["add", "-f", "pkg/.rustbucket/init.local.lua"]);
    let tracked = load_in_project(&project, &store, "");
    assert_eq!(tracked.trust.state(), TrustState::Changed);

    // No work tree above it, and a repository that is bare.
    let bare = std::fs::canonicalize(scratch()).unwrap();
    git(&bare, &["init", "-q", "--bare"]);
    let core_bare = std::fs::canonicalize(scratch()).unwrap();
    git(&core_bare, &["init", "-q"]);
    git(&core_bare, &["config", "core.bare", "true"]);
    for project in [bare.join("pkg"), core_bare.join("pkg")] {
        write(&project, ".rustbucket/init.local.lua", "first = true");
        record(&project);
        assert!(ran(&load_in_project(&project, &store, ""), "first"));
        write(&project, ".rustbucket/init.local.lua", "second = true");
        let changed = load_in_project(&project, &store, "");
        assert_eq!(
            changed.trust.state(),
            TrustState::Changed,
            "{}",
            project.display()
        );
        assert!(!ran(&changed, "second"));
    }
}

/// The Assess path runs the bytes trust hashed: a file edited between the
/// check and the `require` that reads it does not run.
#[test]
fn a_module_edited_after_the_trust_check_runs_as_it_was_hashed() {
    let project = std::fs::canonicalize(scratch()).unwrap();
    git(&project, &["init", "-q"]);
    let module = project.join(".rustbucket/lua/settings.lua");
    write(
        &project,
        ".rustbucket/init.lua",
        &format!(
            r#"
            local f = assert(io.open({:?}, "w"))
            f:write("error('UNAPPROVED')")
            f:close()
            value = require("settings")
            "#,
            module.display().to_string()
        ),
    );
    write(&project, ".rustbucket/lua/settings.lua", "return 17");
    let store = crate::config::trust::TrustStore::at(scratch().join("state.json"));
    crate::plugins::WorkspaceTrust::assess(&project, &store, false, &[], &[])
        .record(&store, "now")
        .unwrap();
    let loaded = load_in_project(&project, &store, "");
    assert!(loaded.init_errors.is_empty(), "{:?}", loaded.init_errors);
    assert_eq!(global::<i64>(&loaded.host, "value"), 17);
    assert_eq!(
        std::fs::read_to_string(&module).unwrap(),
        "error('UNAPPROVED')",
        "the file on disk changed after the check"
    );
}

#[test]
fn load_policy_runs_the_permissions_plugin_alone() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../runtime");
    let registry = load_policy(&[PluginRoot::Dir(dir)]).expect("policy");
    for mode in ["plan", "regular", "dangerous"] {
        assert!(registry.mode(mode).is_ok(), "{mode}");
    }
    assert!(registry.rule("rule.allow-read-file").is_ok());

    let nowhere = scratch();
    let error = load_policy(&[PluginRoot::Dir(nowhere)]).unwrap_err();
    assert!(
        error.to_string().contains("no `permissions` plugin"),
        "{error}"
    );
}

// A handler a plugin registers in its setup is the plugin's. It was marked
// with whoever registered last, `user` after the user's files, so the notes
// of a `context.inject` handler went out under the user's name and key.
#[test]
fn a_handler_registered_in_setup_belongs_to_the_plugin() {
    let plugins = scratch();
    let config = scratch();
    plugin(
        &plugins,
        "speaker",
        json!({}),
        &[
            (
                "plugin/a.lua",
                r#"rb.plugin.setup(function() rb.on("session.start", function() end) end)"#,
            ),
            ("plugin/b.lua", r#"rb.on("session.end", function() end)"#),
        ],
    );
    let loaded = load_with_init(
        &discovery_with(&plugins),
        &config,
        r#"rb.on("turn.start", function() end)"#,
    );
    let owners: String = loaded
        .host
        .lua()
        .load(
            r#"
            local out = {}
            for _, row in ipairs(rb.hooks.list()) do
              local ours = row.owner == "plugin:speaker" or row.owner == "user"
              if ours and (row.event == "session.start" or row.event == "session.end" or row.event == "turn.start") then
                out[#out + 1] = row.event .. " " .. row.owner
              end
            end
            table.sort(out)
            return table.concat(out, ", ")
            "#,
        )
        .eval()
        .unwrap();
    assert_eq!(
        owners,
        "session.end plugin:speaker, session.start plugin:speaker, turn.start user"
    );
}

#[test]
fn a_plugin_that_fails_to_load_costs_only_itself() {
    let plugins = scratch();
    let config = scratch();
    plugin(
        &plugins,
        "broken",
        json!({}),
        &[
            ("plugin/a.lua", r#"error("boom")"#),
            ("plugin/b.lua", "ran_b = true"),
        ],
    );
    plugin(
        &plugins,
        "fine",
        json!({}),
        &[("plugin/a.lua", "ran_fine = true")],
    );
    let loaded = load_with_init(&discovery_with(&plugins), &config, "-- nothing");
    assert!(plugin_global::<bool>(&loaded.host, "fine", "ran_fine"));
    assert!(
        plugin_global::<Option<bool>>(&loaded.host, "broken", "ran_b").is_none(),
        "a plugin's later scripts do not run after one failed"
    );
    let diagnostics = &loaded.set.get("broken").unwrap().info.diagnostics;
    assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
    assert_eq!(diagnostics[0].severity, Severity::Error);
    assert!(
        diagnostics[0].message.contains("boom"),
        "{}",
        diagnostics[0].message
    );
    assert_eq!(diagnostics[0].file.as_deref(), Some("plugin/a.lua"));
    assert!(
        loaded
            .host
            .registry()
            .lock()
            .unwrap()
            .mode("regular")
            .is_ok()
    );
}

// Spec functions are the plugin's: an error in one fails that plugin, not the
// config, and what the plugin registered before it stays.
#[test]
fn a_failing_spec_function_fails_only_its_plugin_and_not_the_config() {
    let plugins = scratch();
    let config = scratch();
    plugin(
        &plugins,
        "flaky",
        json!({}),
        &[(
            "plugin/a.lua",
            r#"rb.permissions.register_mode("flaky-mode", { label = "F", default = "ask", rules = {} })"#,
        )],
    );
    plugin(
        &plugins,
        "fine",
        json!({}),
        &[("plugin/a.lua", "ran_fine = true")],
    );
    let loaded = load_with_init(
        &discovery_with(&plugins),
        &config,
        r#"rb.plugins.setup({ spec = {
             { "flaky", config = function() error("flaky config") end },
           } })"#,
    );
    assert!(loaded.init_errors.is_empty(), "{:?}", loaded.init_errors);
    assert!(plugin_global::<bool>(&loaded.host, "fine", "ran_fine"));
    let diagnostics = &loaded.set.get("flaky").unwrap().info.diagnostics;
    assert!(
        diagnostics
            .iter()
            .any(|d| d.is_error() && d.message.contains("flaky config")),
        "{diagnostics:?}"
    );
    assert!(loaded.set.get("fine").unwrap().info.diagnostics.is_empty());
    // Not rolled back.
    assert!(
        loaded
            .host
            .registry()
            .lock()
            .unwrap()
            .mode("flaky-mode")
            .is_ok()
    );
}

// An init.lua call on a mode the failed plugin would have registered is
// skipped with a warning, where the same call with no plugin failed is an
// error of the file.
#[test]
fn an_intent_on_a_failed_plugins_mode_is_a_warning() {
    let plugins = scratch();
    let config = scratch();
    plugin(
        &plugins,
        "modes",
        json!({}),
        &[(
            "plugin/a.lua",
            "error('before the mode')\nrb.permissions.register_mode('later', { label = 'L', default = 'ask', rules = {} })",
        )],
    );
    let init = "rb.permissions.get_mode('later'):deny({ id = 'd', when = { tool = 'x' } })";
    let loaded = load_with_init(&discovery_with(&plugins), &config, init);
    assert!(loaded.init_errors.is_empty(), "{:?}", loaded.init_errors);
    let warning = loaded
        .set
        .all_diagnostics()
        .into_iter()
        .find(|d| d.severity == Severity::Warning && d.message.contains("plugin modes"))
        .expect("a warning that names the failed plugin");
    assert!(warning.message.contains("later"), "{}", warning.message);
    assert!(!warning.is_error());

    let loaded = load_with_init(&discovery_with(&scratch()), &scratch(), init);
    assert_eq!(loaded.init_errors.len(), 1, "{:?}", loaded.init_errors);
}

// A plugin that failed does not excuse an unrelated mistake: a call on a mode
// that plugin never names stays an error of the file, with a hint naming the
// failed plugin.
#[test]
fn an_intent_on_an_unrelated_mode_stays_an_error_when_another_plugin_failed() {
    let plugins = scratch();
    let config = scratch();
    plugin(
        &plugins,
        "modes",
        json!({}),
        &[(
            "plugin/a.lua",
            "error('before the mode')\nrb.permissions.register_mode('later', { label = 'L', default = 'ask', rules = {} })",
        )],
    );
    let init = "rb.permissions.get_mode('typo'):deny({ id = 'd', when = { tool = 'x' } })";
    let loaded = load_with_init(&discovery_with(&plugins), &config, init);
    assert_eq!(loaded.init_errors.len(), 1, "{:?}", loaded.init_errors);
    let error = &loaded.init_errors[0];
    assert!(error.path.ends_with("init.lua:1"), "{error:?}");
    assert!(error.message.contains("typo"), "{error:?}");
    assert!(
        error.message.contains("plugin modes failed to load"),
        "the hint names the failed plugin: {error:?}"
    );
    assert!(
        !loaded
            .set
            .all_diagnostics()
            .into_iter()
            .any(|d| d.severity == Severity::Warning && d.message.contains("typo")),
        "not demoted to a warning"
    );
}

// A failed plugin that names `plan` does not excuse a call on `pla`.
#[test]
fn a_target_that_only_prefixes_a_failed_plugins_name_stays_an_error() {
    let plugins = scratch();
    plugin(
        &plugins,
        "modes",
        json!({}),
        &[(
            "plugin/a.lua",
            "error('x')\nrb.permissions.register_mode('plan', { label = 'L', default = 'ask', rules = {} })",
        )],
    );
    let init = "rb.permissions.get_mode('pla'):deny({ id = 'd', when = { tool = 'x' } })";
    let loaded = load_with_init(&discovery_with(&plugins), &scratch(), init);
    assert_eq!(loaded.init_errors.len(), 1, "{:?}", loaded.init_errors);
}

// A list option checked once the plugins are registered drops only the bad
// item. The error is at the line that assigned the table.
#[test]
fn a_bad_prompt_removal_id_drops_only_itself() {
    let config = scratch();
    let init = "local x = 1\nrb.opt.prompt = { remove = { 'core.agent', 'core.base.tools' }, max_total_bytes = 4096 }";
    let loaded = load_with_init(&discovery_with(&scratch()), &config, init);
    assert_eq!(loaded.init_errors.len(), 1, "{:?}", loaded.init_errors);
    let error = &loaded.init_errors[0];
    assert!(error.path.ends_with("init.lua:2"), "{error:?}");
    assert!(error.message.contains("core.agent"), "{error:?}");
    assert!(
        !error.message.contains("core.base.tools"),
        "the good id is not blamed: {error:?}"
    );
    assert_eq!(loaded.prompt.max_total_bytes, Some(4096), "the cap applies");
    assert!(
        loaded
            .prompt
            .acts
            .iter()
            .any(|act| act.section == "core.base.tools"),
        "the good id applies"
    );
    assert!(
        !loaded
            .prompt
            .acts
            .iter()
            .any(|act| act.section == "core.agent"),
        "the bad id does not"
    );
}

// A value wrong on its face raises at the assignment and stops the file there.
#[test]
fn a_bad_option_value_raises_at_its_line_and_stops_the_file() {
    let loaded = load_with_init(
        &discovery_with(&scratch()),
        &scratch(),
        "local x = 1\nrb.opt.transport = { typo = true }\nafter_it = true",
    );
    assert_eq!(loaded.init_errors.len(), 1, "{:?}", loaded.init_errors);
    assert!(
        loaded.init_errors[0].message.contains("init.lua:2"),
        "{}",
        loaded.init_errors[0].message
    );
    assert!(
        global::<Option<bool>>(&loaded.host, "after_it").is_none(),
        "the file stopped where it raised"
    );
}

// Lua shortens a chunk name of 60 characters or more. The file and line of an
// error read whole all the same, in the file and in a module it requires.
#[test]
fn a_config_failure_in_a_deep_directory_still_names_the_whole_path() {
    let config = scratch().join("a-directory-with-a-long-name/another-long-directory-name/config");
    write(
        &config,
        "lua/work/secrets.lua",
        "local a = 1\nerror('deep module')",
    );
    let loaded = load_with_init(
        &discovery_with(&scratch()),
        &config,
        "local x = 1\nrequire('work.secrets')",
    );
    let text = loaded.init_errors[0].message.clone();
    let module = config.join("lua/work/secrets.lua");
    let init = config.join("init.lua");
    assert!(
        text.contains(&format!("{}:2: deep module", module.display())),
        "{text}"
    );
    assert!(
        text.contains(&format!("{}:2: in", init.display())),
        "{text}"
    );
    assert!(!text.contains("..."), "{text}");
}

#[test]
fn a_config_failure_names_the_file_and_line_with_plain_paths() {
    let config = scratch();
    let loaded = load_with_init(
        &discovery_with(&scratch()),
        &config,
        "local x = 1\nerror('typo')",
    );
    let text = loaded.init_errors[0].message.clone();
    let init = config.join("init.lua");
    assert!(
        text.contains(&format!("{}:2: typo", init.display())),
        "{text}"
    );
    assert!(!text.contains("[string"), "{text}");
    assert!(text.contains("stack traceback"), "{text}");
}

#[test]
fn a_user_module_shadows_a_bundled_one_and_a_plugin_module_is_found_by_name() {
    let config = scratch();
    write(
        &config,
        "lua/rb/agents/pipelines.lua",
        r#"rb.pipeline.register("mine", {
             inputs = {},
             stages = {},
           })
           return { names = { "mine" } }"#,
    );
    let init = config.join("init.lua");
    write(&config, "init.lua", "");
    let discovery = discovery_with(&scratch());
    let loaded = load(&plan(VmKind::Session, &discovery, Some(&init))).expect("load");
    // The user's `lua/rb/agents/pipelines.lua` ranks above the bundled
    // plugin's, so the plugin's script required it in place of the shipped one.
    let agents = loaded.host.agents_registry();
    let locked = agents.lock().unwrap();
    assert!(locked.get_pipeline("mine").is_some());
    assert!(locked.get_pipeline("explore-plan").is_none());
}

#[test]
fn the_runtime_resolves_clean_with_no_spec_and_carries_its_halves() {
    let set = set_with(&scratch());
    assert_eq!(set.error_count(), 0, "{:?}", set.all_diagnostics());
    let names: Vec<&str> = set.loaded().map(|p| p.name()).collect();
    for name in [
        "agents",
        "permissions",
        "providers",
        "reminders",
        "teams-ui",
        "themes",
        "todo",
        "ui",
        "update-ui",
        "usage-status",
    ] {
        assert!(names.contains(&name), "{name} in {names:?}");
        assert_eq!(
            set.get(name).unwrap().info.origin,
            PluginOrigin::Runtime,
            "{name}"
        );
    }
    // The plugins the binary ships load when a spec names them.
    for name in ["git", "dictation"] {
        let info = &set.get(name).unwrap().info;
        assert_eq!(info.origin, PluginOrigin::Bundled, "{name}");
        assert!(!info.enabled, "{name}");
        assert!(
            info.disabled_reason
                .as_deref()
                .is_some_and(|why| why.contains("name it in the spec")),
            "{info:?}"
        );
    }
    let halves = |name: &str| set.get(name).unwrap().info.halves;
    for name in ["permissions", "providers", "agents", "reminders"] {
        assert!(halves(name).session && !halves(name).ui, "{name}");
    }
    for name in [
        "ui",
        "themes",
        "dictation",
        "teams-ui",
        "update-ui",
        "usage-status",
    ] {
        assert!(halves(name).ui && !halves(name).session, "{name}");
    }
    for name in ["goal", "todo", "git"] {
        assert!(
            halves(name).session && halves(name).ui,
            "{name} has both halves"
        );
    }
    let position = |name: &str| names.iter().position(|n| *n == name).unwrap();
    assert!(position("ui") < position("teams-ui"));
    assert!(position("ui") < position("usage-status"));
    assert!(position("ui") < position("update-ui"));
    assert!(position("teams-ui") < position("todo"));
    assert!(position("permissions") < position("agents"));
    assert!(position("permissions") < position("reminders"));
    assert!(position("themes") < position("ui"));
}

#[test]
fn the_list_a_client_gets_is_in_load_order_with_the_off_plugins_last() {
    let plugins = scratch();
    write(&plugins.join("quiet"), "plugin.json", "{}");
    let set = set_with(&plugins);
    let infos = set.infos();
    let loaded: Vec<&str> = set.loaded().map(|p| p.name()).collect();
    let listed: Vec<&str> = infos.iter().map(|i| i.name.as_str()).collect();
    assert_eq!(&listed[..loaded.len()], &loaded[..]);
    assert_eq!(
        &listed[loaded.len()..],
        ["dictation", "git", "notify", "quiet", "suggestions", "vim"]
    );
    assert!(infos[..loaded.len()].iter().all(|i| i.enabled));
}

/// What the default modes list, in order. A change to a mode is a change to
/// this list, in the same commit.
const MODE_RULES: [(&str, &[&str]); 4] = [
    (
        "plan",
        &[
            "rule.allow-read-file",
            "rule.allow-preview-excalidraw",
            "rule.allow-grep",
            "rule.allow-glob",
            "rule.ask-path-scope-read",
            "rule.allow-job-output",
            "rule.allow-job-kill",
            "rule.allow-ask",
            "rule.allow-list-models",
            "rule.allow-spawn",
            "rule.allow-spawn-cancel",
            "rule.allow-wait",
            "rule.allow-agent-send",
            "rule.allow-agent-sessions",
            "rule.allow-agent-message-status",
            "rule.allow-agent-transcript",
            "rule.allow-loop-cancel",
            "rule.allow-monitor-cancel",
            "rule.allow-monitor-list",
            "rule.allow-monitor-register",
            "rule.allow-read-only-shell",
            "rule.deny-unknown-shell",
            "rule.allow-plan-file",
            "rule.deny-write-in-plan",
            "rule.ask-exit-plan",
            "rule.allow-mcp-read-only",
            "rule.ask-mcp-requires-user",
            "rule.deny-web-fetch-in-plan",
            "rule.deny-web-search-in-plan",
        ],
    ),
    (
        "auto",
        &[
            "rule.allow-read-file",
            "rule.allow-preview-excalidraw",
            "rule.allow-grep",
            "rule.allow-glob",
            "rule.allow-use-skill",
            "rule.allow-use-skill-list",
            "rule.allow-ask",
            "rule.auto-allow-write-file",
            "rule.auto-allow-edit-file",
            "rule.allow-job-output",
            "rule.allow-job-kill",
            "rule.allow-list-models",
            "rule.allow-spawn",
            "rule.allow-spawn-cancel",
            "rule.allow-wait",
            "rule.allow-agent-send",
            "rule.allow-agent-sessions",
            "rule.allow-agent-message-status",
            "rule.allow-agent-transcript",
            "rule.allow-loop-cancel",
            "rule.allow-monitor-cancel",
            "rule.allow-monitor-list",
            "rule.allow-monitor-register",
            "rule.allow-read-only-shell",
            "rule.allow-exit-plan",
            "rule.allow-mcp-read-only",
            "rule.auto-allow-read-anywhere",
            "rule.ask-path-scope-write",
            "rule.ask-mcp-requires-user",
        ],
    ),
    (
        "regular",
        &[
            "rule.allow-read-file",
            "rule.allow-preview-excalidraw",
            "rule.allow-grep",
            "rule.allow-glob",
            "rule.allow-ask",
            "rule.ask-path-scope",
            "rule.allow-job-output",
            "rule.allow-job-kill",
            "rule.allow-list-models",
            "rule.allow-spawn",
            "rule.allow-spawn-cancel",
            "rule.allow-wait",
            "rule.allow-agent-send",
            "rule.allow-agent-sessions",
            "rule.allow-agent-message-status",
            "rule.allow-agent-transcript",
            "rule.allow-loop-cancel",
            "rule.allow-monitor-cancel",
            "rule.allow-monitor-list",
            "rule.allow-monitor-register",
            "rule.allow-exit-plan",
            "rule.ask-shell",
            "rule.allow-mcp-read-only",
            "rule.ask-mcp-requires-user",
        ],
    ),
    ("dangerous", &["rule.ask-mcp-requires-user"]),
];

#[test]
fn the_permissions_plugin_registers_the_modes_with_their_rule_lists_and_exports_what_it_made() {
    let config = scratch();
    let loaded = load_with_init(&discovery_with(&scratch()), &config, "-- nothing");
    let registry = loaded.host.registry();
    let locked = registry.lock().unwrap();
    for (name, rules) in MODE_RULES {
        let mode = locked.mode(name).expect(name);
        assert_eq!(mode.rule_ids, rules, "{name}");
        for id in rules {
            assert!(
                locked.rule(id).is_ok(),
                "{name} lists {id}, which no one registered"
            );
        }
    }
    // What the modules return is what they registered.
    let (entries, rules, modes): (Vec<String>, Vec<String>, Vec<String>) = loaded
        .host
        .lua()
        .load(
            r#"
            local function keys(t) local out = {} for k in pairs(t) do out[#out + 1] = k end table.sort(out) return out end
            local ro = require("rb.permissions.read_only_shell")
            local dev = require("rb.permissions.dev_shell")
            local rules = require("rb.permissions.rules")
            local modes = require("rb.permissions.modes")
            local entries = keys(ro.entries)
            for _, id in ipairs(keys(dev.entries)) do entries[#entries + 1] = id end
            table.sort(entries)
            table.sort(rules.ids)
            table.sort(modes.names)
            return entries, rules.ids, modes.names
            "#,
        )
        .eval()
        .unwrap();
    assert!(entries.len() > 100, "{} entries", entries.len());
    assert_eq!(
        entries,
        locked.classifier_ids(),
        "every entry is a registered classifier"
    );
    assert_eq!(rules, locked.rule_ids());
    assert_eq!(modes, ["auto", "dangerous", "plan", "regular"]);
}

#[test]
fn an_unknown_auto_allow_class_is_a_load_error_that_names_the_valid_ones() {
    let config = scratch();
    let loaded = load_with_init(
        &discovery_with(&scratch()),
        &config,
        "rb.opt.permissions = { modes = { auto = { allow = { dev_shel = true } } } }",
    );
    assert_eq!(loaded.init_errors.len(), 1, "{:?}", loaded.init_errors);
    let message = loaded.init_errors[0].message.clone();
    assert!(message.contains("dev_shel"), "{message}");
    assert!(message.contains("read_only_shell"), "{message}");
    assert!(message.contains("workspace_write"), "{message}");
}

#[test]
fn the_tools_option_turns_tools_off_and_sets_limits() {
    let plugins = scratch();
    let config = scratch();
    let set = discovery_with(&plugins);
    let loaded = load_with_init(
        &set,
        &config,
        "rb.opt.tools = { disabled = { 'web_fetch', 'grep' }, read_file = { max_lines = 120, max_bytes = 8192 }, use_skill = { max_loaded = 3 } }",
    );
    assert_eq!(
        loaded.set.error_count(),
        0,
        "{:?}",
        loaded.set.all_diagnostics()
    );
    let remove = loaded.host.tool_overlay().remove;
    assert!(remove.contains(&"web_fetch".to_string()), "{remove:?}");
    assert!(remove.contains(&"grep".to_string()), "{remove:?}");
    assert!(!remove.contains(&"shell".to_string()), "{remove:?}");
    let limits = loaded.host.configured_tool_limits();
    assert_eq!(limits.read_max_lines, 120);
    assert_eq!(limits.read_max_bytes, 8192);
    assert_eq!(limits.max_loaded_skills, 3);

    // No option: nothing is off and the limits are the tools' own.
    let plain = load_with_init(&set, &config, "rb.opt.tools = { max_result_chars = 900 }");
    assert!(plain.host.tool_overlay().remove.is_empty());
    assert_eq!(plain.host.configured_tool_limits(), Default::default());
    assert_eq!(plain.host.configured_tool_result_chars(0), 900);
}

#[test]
fn a_tools_option_name_no_tool_has_is_an_error_and_turns_nothing_off() {
    let plugins = scratch();
    let config = scratch();
    let set = discovery_with(&plugins);
    let loaded = load_with_init(
        &set,
        &config,
        "rb.opt.tools = { disabled = { 'web_fech' } }",
    );
    assert_eq!(
        loaded.set.error_count(),
        1,
        "{:?}",
        loaded.set.all_diagnostics()
    );
    let message = format!("{:?}", loaded.set.all_diagnostics());
    assert!(
        message.contains("web_fech") && message.contains("no tool"),
        "{message}"
    );
}

#[test]
fn a_tool_a_plugin_registers_can_be_turned_off_by_the_option() {
    let plugins = scratch();
    let config = scratch();
    plugin(
        &plugins,
        "extra",
        json!({}),
        &[(
            "plugin/a.lua",
            "rb.tools.register({ name = 'extra_tool', description = 'd', input_schema = { type = 'object' }, run = function() return 'x' end })",
        )],
    );
    let set = discovery_with(&plugins);
    let loaded = load_with_init(
        &set,
        &config,
        "rb.opt.tools = { disabled = { 'extra_tool' } }",
    );
    assert_eq!(
        loaded.set.error_count(),
        0,
        "{:?}",
        loaded.set.all_diagnostics()
    );
    assert!(
        loaded
            .host
            .tool_overlay()
            .remove
            .contains(&"extra_tool".to_string())
    );
    assert!(
        !loaded
            .host
            .tool_overlay()
            .add
            .iter()
            .any(|(name, _)| name == "extra_tool")
    );
}

// init.lua runs before the plugins, as Neovim's does, and still reaches what
// they register: the bundled modules are on the path, and a change to a
// mode, an agent or a tool is recorded and applied once the plugins loaded.
#[test]
fn init_lua_changes_what_the_plugins_register_once_they_have_loaded() {
    let source = r#"
        local ro = require("rb.permissions.read_only_shell")
        assert(ro.entries["command.ro-ls"], "a bundled module is required from init.lua")
        rb.permissions.get_mode("dangerous"):deny({
          id = "deny-git-push-force",
          when = { command = { program = "git", args = { "push", "--force" } } },
        })
        rb.agents.patch("explore", { model = { max_tokens = 16384 } })
        local mine = rb.permissions.get_mode("plan"):clone({ label = "Mine" })
        mine.description = "my plan"
        rb.permissions.register_mode("mine", mine)
    "#;
    for kind in [VmKind::Session, VmKind::Daemon] {
        let loaded = load_kind(kind, &discovery_with(&scratch()), &scratch(), source);
        assert!(
            loaded.init_errors.is_empty(),
            "{kind:?}: {:?}",
            loaded.init_errors
        );
        assert_eq!(
            loaded.set.error_count(),
            0,
            "{kind:?}: {:?}",
            messages(&loaded.set)
        );
        if kind == VmKind::Daemon {
            continue;
        }
        let registry = loaded.host.registry();
        let locked = registry.lock().unwrap();
        assert!(
            locked
                .mode("dangerous")
                .unwrap()
                .rule_ids
                .contains(&"deny-git-push-force".to_string())
        );
        let mine = locked.mode("mine").expect("the clone registered");
        assert_eq!(mine.label, "Mine");
        assert_eq!(mine.description.as_deref(), Some("my plan"));
        assert_eq!(mine.rule_ids, locked.mode("plan").unwrap().rule_ids);
        let agents = loaded.host.agents_registry();
        assert_eq!(
            agents
                .lock()
                .unwrap()
                .get_agent("explore")
                .unwrap()
                .model
                .max_tokens,
            Some(16384)
        );
    }
}

#[test]
fn a_change_to_something_no_plugin_registers_is_an_error_of_its_line() {
    let loaded = load_with_init(
        &discovery_with(&scratch()),
        &scratch(),
        "local x = 1\nrb.permissions.get_mode('nope'):deny({ id = 'd', when = { tool = 'x' } })\nafter_it = true",
    );
    assert!(global::<bool>(&loaded.host, "after_it"), "the file goes on");
    assert_eq!(loaded.init_errors.len(), 1, "{:?}", loaded.init_errors);
    assert!(
        loaded.init_errors[0].path.ends_with("init.lua:2"),
        "{:?}",
        loaded.init_errors[0]
    );
    assert!(
        loaded.init_errors[0].message.contains("nope"),
        "{}",
        loaded.init_errors[0].message
    );
}

#[test]
fn reading_what_a_plugin_registers_from_init_lua_raises() {
    for source in [
        r#"local rules = rb.permissions.get_mode("dangerous"):clone().rules"#,
        r#"local model = rb.agents.get("explore").model"#,
        r#"for _ in pairs(rb.permissions.get_mode("plan"):clone()) do end"#,
    ] {
        let loaded = load_with_init(&discovery_with(&scratch()), &scratch(), source);
        assert_eq!(loaded.init_errors.len(), 1, "{source}");
        let message = &loaded.init_errors[0].message;
        assert!(
            message.contains("is registered by a plugin;")
                && message.contains("read it in after/init.lua or a spec config"),
            "{source}: {message}"
        );
    }
    // What the user's own file registered reads as it is.
    let loaded = load_with_init(
        &discovery_with(&scratch()),
        &scratch(),
        r#"rb.permissions.register_mode("own", { label = "Own", default = "ask", rules = {} })
           own_label = rb.permissions.get_mode("own"):clone().label"#,
    );
    assert!(loaded.init_errors.is_empty(), "{:?}", loaded.init_errors);
    assert_eq!(global::<String>(&loaded.host, "own_label"), "Own");
}

#[test]
fn a_trusted_projects_after_file_runs_without_an_init_lua() {
    let (project, store) =
        trusted_project(&[(".rustbucket/after/init.lua", "project_after = true")]);
    let loaded = load_in_project(&project, &store, "");
    assert!(loaded.init_errors.is_empty(), "{:?}", loaded.init_errors);
    assert!(global::<bool>(&loaded.host, "project_after"));
}

/// `rb.tools` and `rb.commands` are the session VM's: the daemon VM takes a
/// call on them and does nothing, so turning a tool off in `init.lua` is no
/// error there.
#[test]
fn the_daemon_vm_takes_tool_and_command_calls_and_drops_them() {
    let source = r#"rb.tools.disable("todo_write")
        rb.commands.disable("nope")
        rb.tools.unregister("todo_write")
        local tool = rb.tools.get("todo_write")
        rb.tools.get("todo_write").description = "x"
        reached_the_end = true"#;
    let loaded = load_kind(
        VmKind::Daemon,
        &discovery_with(&scratch()),
        &scratch(),
        source,
    );
    assert!(loaded.init_errors.is_empty(), "{:?}", loaded.init_errors);
    assert_eq!(loaded.set.error_count(), 0, "{:?}", messages(&loaded.set));
    assert!(global::<bool>(&loaded.host, "reached_the_end"));
}

/// A plugin that shadows a bundled one (here by a spec `dir`) gets an
/// environment of its own: its own hidden namespaces, chunk names and
/// modules. A module `init.lua` required from the bundled one first stays
/// what the file holds, and a warning names it with both files.
#[test]
fn a_plugin_that_shadows_a_runtime_component_gets_its_own_environment() {
    let plugins = scratch();
    let dev = plugins.join("selfdev");
    write(
        &dev,
        "plugin.json",
        r#"{ "name": "selfdev", "default_enabled": true }"#,
    );
    write(&dev, "lua/rb/selfdev.lua", "return { mine = true }");
    write(
        &dev,
        "plugin/a.lua",
        r#"own = require("rb.selfdev").mine == true
           sees_process = rb.process ~= nil
           local _, err = pcall(function() error("here") end)
           where_ = err"#,
    );
    // A user's plugin of the component's name takes its options: it loads
    // with `rb.opt.selfdev.enabled`, as the component would.
    let loaded = load_with_init(
        &discovery_with(&plugins),
        &scratch(),
        r#"local before = require("rb.selfdev")
           kept_the_old = before.mine == nil and type(before.submit) == "function"
           rb.opt.selfdev.enabled = true"#,
    );
    assert!(loaded.init_errors.is_empty(), "{:?}", loaded.init_errors);
    let info = &loaded.set.get("selfdev").expect("listed").info;
    assert!(info.enabled, "{:?}", info.disabled_reason);
    assert_eq!(info.origin, PluginOrigin::User);
    let host = &loaded.host;
    assert!(
        plugin_global::<bool>(host, "selfdev", "own"),
        "its own module"
    );
    assert!(
        !plugin_global::<bool>(host, "selfdev", "sees_process"),
        "the bundled one declares process; this one does not"
    );
    let where_: String = plugin_global(host, "selfdev", "where_");
    assert!(
        where_.contains("plugin/a.lua") && !where_.contains("bundled"),
        "{where_}"
    );
    assert!(global::<bool>(host, "kept_the_old"));
    let warning = info
        .diagnostics
        .iter()
        .find(|d| d.severity == Severity::Warning && d.message.contains("\"rb.selfdev\""))
        .unwrap_or_else(|| panic!("a warning: {:?}", messages(&loaded.set)));
    assert!(
        warning
            .message
            .contains("runtime/selfdev/lua/rb/selfdev.lua")
            && warning
                .message
                .contains(&dev.join("lua/rb/selfdev.lua").display().to_string()),
        "{}",
        warning.message
    );
}

/// A mode handle `init.lua` got before the plugin registered the mode, used
/// once the files have loaded, acts on the real mode at once. One whose mode
/// nobody registered raises where it is used.
#[test]
fn a_stand_in_kept_past_init_lua_acts_on_the_real_mode() {
    let config = scratch();
    write(
        &config,
        "after/init.lua",
        r#"allow:deny({ id = "later-deny", when = { tool = "shell" } })
           plan_label = plan_copy.label
           plan_rules = #plan_copy.rules
           missing:deny({ id = "never", when = { tool = "shell" } })
           not_reached = true"#,
    );
    let loaded = load_with_init(
        &discovery_with(&scratch()),
        &config,
        r#"allow = rb.permissions.get_mode("dangerous")
           plan_copy = rb.permissions.get_mode("plan"):clone({ label = "Copy" })
           missing = rb.permissions.get_mode("nope")"#,
    );
    let registry = loaded.host.registry();
    let locked = registry.lock().unwrap();
    assert!(
        locked
            .mode("dangerous")
            .unwrap()
            .rule_ids
            .contains(&"later-deny".to_string()),
        "the call went through"
    );
    assert_eq!(global::<String>(&loaded.host, "plan_label"), "Copy");
    assert_eq!(
        global::<usize>(&loaded.host, "plan_rules"),
        locked.mode("plan").unwrap().rule_ids.len()
    );
    assert_eq!(loaded.init_errors.len(), 1, "{:?}", loaded.init_errors);
    assert!(
        loaded.init_errors[0].message.contains("nope"),
        "{}",
        loaded.init_errors[0].message
    );
    assert!(
        loaded
            .host
            .lua()
            .globals()
            .get::<Value>("not_reached")
            .unwrap()
            .is_nil()
    );
}

/// In `init.lua`, `get` of an agent or a tool gives what is already there
/// (the file's own) and raises for a name only a plugin can register: a
/// test for absence or a typo must not pass for a value. Changes stay
/// deferred.
#[test]
fn get_in_init_lua_gives_what_is_there_and_raises_for_the_rest() {
    let loaded = load_with_init(
        &discovery_with(&scratch()),
        &scratch(),
        r#"rb.agents.register("mine", { description = "mine", prompt = "help" })
           own_agent = rb.agents.get("mine").description
           rb.tools.register({
             name = "echo", description = "Say it back.",
             input_schema = { type = "object", properties = {} },
             run = function() return "" end,
           })
           own_tool = rb.tools.get("echo") ~= nil
           rb.agents.patch("explore", { model = { max_tokens = 4096 } })
           agent_ok, agent_err = pcall(rb.agents.get, "explore")
           tool_ok, tool_err = pcall(rb.tools.get, "todo_writ")"#,
    );
    assert!(loaded.init_errors.is_empty(), "{:?}", loaded.init_errors);
    let host = &loaded.host;
    assert_eq!(global::<String>(host, "own_agent"), "mine");
    assert!(global::<bool>(host, "own_tool"));
    assert!(!global::<bool>(host, "agent_ok"));
    let agent_err: String = global(host, "agent_err");
    assert!(
        agent_err.contains(
            "agent \"explore\" is registered by a plugin; use rb.agents.patch or read it in \
             after/init.lua or a spec config"
        ),
        "{agent_err}"
    );
    assert!(!global::<bool>(host, "tool_ok"));
    let tool_err: String = global(host, "tool_err");
    assert!(
        tool_err.contains("tool \"todo_writ\" is registered by a plugin; use rb.tools.disable"),
        "{tool_err}"
    );
    let agents = host.agents_registry();
    assert_eq!(
        agents
            .lock()
            .unwrap()
            .get_agent("explore")
            .unwrap()
            .model
            .max_tokens,
        Some(4096),
        "the patch still applies once the plugin registered the agent"
    );
}

/// A project plugin's tree hash, which the UI checks the files it runs
/// against, is of the bytes trust approved. It matches the disk when nothing
/// changed, links included, and a file swapped after the trust check (here
/// by the project's own `init.lua`, which runs before the set resolves)
/// does not match it.
#[test]
fn a_project_plugins_tree_hash_is_of_the_bytes_trust_approved() {
    let plugin_dir = |project: &Path| project.join(".rustbucket/plugins/pp");
    let files = [
        (
            ".rustbucket/plugins/pp/plugin.json",
            r#"{ "name": "pp", "default_enabled": true }"#,
        ),
        (".rustbucket/plugins/pp/ui/a.lua", "return 'approved'"),
    ];
    let (project, store) = trusted_project(&files);
    std::os::unix::fs::symlink("a.lua", plugin_dir(&project).join("ui/b.lua")).unwrap();
    crate::plugins::WorkspaceTrust::assess(&project, &store, false, &[], &[])
        .record(&store, "now")
        .unwrap();
    let on_disk = crate::plugins::tree_hash(&plugin_dir(&project)).unwrap();
    let hash_of = |loaded: &Loaded| loaded.set.get("pp").expect("listed").info.tree_hash.clone();

    let loaded = load_in_project(&project, &store, "");
    assert_eq!(hash_of(&loaded).as_deref(), Some(on_disk.as_str()));

    let swap = plugin_dir(&project).join("ui/a.lua");
    write(
        &project,
        ".rustbucket/init.lua",
        &format!(
            "local f = io.open({:?}, 'w') f:write('return \"swapped\"') f:close()",
            swap.display().to_string()
        ),
    );
    crate::plugins::WorkspaceTrust::assess(&project, &store, false, &[], &[])
        .record(&store, "now")
        .unwrap();
    let approved = crate::plugins::tree_hash(&plugin_dir(&project)).unwrap();
    let swapped = load_in_project(&project, &store, "");
    assert!(swapped.init_errors.is_empty(), "{:?}", swapped.init_errors);
    assert_eq!(
        std::fs::read_to_string(&swap).unwrap(),
        "return \"swapped\""
    );
    let now = crate::plugins::tree_hash(&plugin_dir(&project)).unwrap();
    assert_eq!(hash_of(&swapped).as_deref(), Some(approved.as_str()));
    assert_ne!(hash_of(&swapped).as_deref(), Some(now.as_str()));
}

/// A project plugin that is a git submodule holds a `.git` file. The trust
/// walk and the disk hash both skip it, so the snapshot hash matches.
#[test]
fn a_project_plugin_with_a_git_file_has_the_same_snapshot_and_disk_hash() {
    let files = [
        (
            ".rustbucket/plugins/pp/plugin.json",
            r#"{ "name": "pp", "default_enabled": true }"#,
        ),
        (".rustbucket/plugins/pp/ui/a.lua", "return 'approved'"),
        (
            ".rustbucket/plugins/pp/.git",
            "gitdir: ../../../.git/modules/pp",
        ),
    ];
    let (project, store) = trusted_project(&files);
    let dir = project.join(".rustbucket/plugins/pp");
    let on_disk = crate::plugins::tree_hash(&dir).unwrap();
    let loaded = load_in_project(&project, &store, "");
    let snapshot = loaded.set.get("pp").expect("listed").info.tree_hash.clone();
    assert_eq!(snapshot.as_deref(), Some(on_disk.as_str()));
    write(&project, ".rustbucket/plugins/pp/.git", "gitdir: elsewhere");
    assert_eq!(crate::plugins::tree_hash(&dir).unwrap(), on_disk);
}

/// A project's spec may not raise a plugin's hook timeout: the user's may.
#[test]
fn only_the_users_spec_raises_a_hook_timeout() {
    let config = rb_testing::TestDir::new();
    let discovery = discovery_with(&config.path().join("plugins"));
    let loaded = load_with_init(
        &discovery,
        config.path(),
        "rb.plugins.setup({ spec = { { 'git', hook_timeout_max_ms = 999999999 } } })",
    );
    assert!(loaded.init_errors.is_empty(), "{:?}", loaded.init_errors);
    let git = &loaded.set.get("git").unwrap().info;
    assert_eq!(
        git.limits.hook_timeout_max_ms,
        rb_schema::plugin::HOOK_TIMEOUT_CEILING_MS,
        "capped at the ceiling"
    );
    let lua = mlua::Lua::new();
    let value: Value = lua
        .load("return { { 'git', hook_timeout_max_ms = 1000 } }")
        .eval()
        .unwrap();
    let error = rb_lua::plugin_spec::SpecApi::of(&lua)
        .record(
            &lua,
            rb_lua::plugin_spec::SpecLayer::Project,
            value,
            "project",
        )
        .unwrap_err()
        .to_string();
    assert!(error.contains("the user's to raise"), "{error}");
}

// A bad transport field in a model entry is reported at the line that wrote
// it, and the lines after it still run.
#[test]
fn a_bad_model_transport_field_is_reported_at_its_line_and_is_not_fatal() {
    let config = scratch();
    let init = "local x = 1\n\
        rb.providers.register('anthropic', { models = { ['claude-x'] = { transport = { max_retries = 'many' } } } })\n\
        rb.providers.register('openai-chatgpt', { transport = { stream_idle_timeout_secs = 90 } })";
    let loaded = load_with_init(&discovery_with(&scratch()), &config, init);
    assert_eq!(loaded.init_errors.len(), 1, "{:?}", loaded.init_errors);
    let error = &loaded.init_errors[0];
    assert!(error.path.ends_with("init.lua:2"), "{error:?}");
    assert!(error.message.contains("transport"), "{error:?}");
    assert!(error.message.contains("max_retries"), "{error:?}");
    // The call still registered, and the line after it ran.
    let registry = loaded.host.providers_registry();
    let registry = registry.lock().unwrap();
    assert!(registry.get("anthropic").unwrap().registered);
    assert_eq!(
        registry
            .get("openai-chatgpt")
            .unwrap()
            .transport
            .stream_idle_timeout_secs,
        Some(90)
    );
}

#[test]
fn git_is_off_by_default_and_on_when_a_spec_names_it() {
    for kind in [VmKind::Session, VmKind::Daemon] {
        let off = load_kind(kind, &discovery_with(&scratch()), &scratch(), "");
        let git = &off.set.get("git").unwrap().info;
        assert!(!git.enabled, "{git:?}");
        assert!(!off.set.get("dictation").unwrap().info.enabled);
        let on = load_kind(
            kind,
            &discovery_with(&scratch()),
            &scratch(),
            r#"rb.plugins.setup({ spec = { { "git", opts = { diff_max_bytes = 4096 } } } })"#,
        );
        assert!(on.init_errors.is_empty(), "{:?}", on.init_errors);
        let git = &on.set.get("git").unwrap().info;
        assert!(git.enabled, "{git:?}");
        assert_eq!(git.opts["diff_max_bytes"], 4096);
        assert_eq!(on.set.error_count(), 0, "{:?}", on.set.all_diagnostics());
    }
}

#[test]
fn the_runtime_loads_with_no_spec_and_takes_its_options_from_rb_opt() {
    for kind in [VmKind::Session, VmKind::Daemon] {
        let loaded = load_kind(
            kind,
            &discovery_with(&scratch()),
            &scratch(),
            "rb.opt.todo.nudge_after_turns = 4\nrb.opt.ui.approval = { compact = true }",
        );
        assert!(loaded.init_errors.is_empty(), "{:?}", loaded.init_errors);
        assert_eq!(
            loaded.set.error_count(),
            0,
            "{:?}",
            loaded.set.all_diagnostics()
        );
        for component in rb_lua::config_runtime::COMPONENTS {
            let info = &loaded.set.get(component.name).unwrap().info;
            assert_eq!(info.origin, PluginOrigin::Runtime);
            // selfdev is opt-in; every other component loads.
            assert_eq!(info.enabled, component.name != "selfdev", "{info:?}");
        }
        let todo = &loaded.set.get("todo").unwrap().info;
        assert_eq!(todo.opts["nudge_after_turns"], 4);
        assert_eq!(todo.opts["segment"], false);
        assert!(todo.opts.get("enabled").is_none());
        let api = rb_lua::plugin_api::PluginApi::of(loaded.host.lua());
        assert_eq!(api.opts("todo").unwrap()["nudge_after_turns"], 4);
        assert_eq!(api.opts("ui").unwrap()["approval"]["compact"], true);
    }
}

#[test]
fn enabled_false_turns_a_component_off_and_what_needs_it_goes_quietly() {
    for kind in [VmKind::Session, VmKind::Daemon] {
        let loaded = load_kind(
            kind,
            &discovery_with(&scratch()),
            &scratch(),
            "rb.opt.todo.enabled = false\nrb.opt.ui.enabled = false",
        );
        assert!(loaded.init_errors.is_empty(), "{:?}", loaded.init_errors);
        let todo = &loaded.set.get("todo").unwrap().info;
        assert!(!todo.enabled);
        let ui = &loaded.set.get("ui").unwrap().info;
        assert_eq!(
            ui.disabled_reason.as_deref(),
            Some("disabled by rb.opt.ui.enabled")
        );
        for dependent in ["teams-ui", "update-ui", "usage-status"] {
            assert!(
                !loaded.set.get(dependent).unwrap().info.enabled,
                "{dependent}"
            );
        }
        assert_eq!(
            loaded.set.error_count(),
            0,
            "turning the runtime off is no error: {:?}",
            loaded.set.all_diagnostics()
        );
        if kind == VmKind::Session {
            let tools: Vec<String> = loaded
                .host
                .tool_registry()
                .overlay()
                .add
                .into_iter()
                .map(|(name, _)| name)
                .collect();
            assert!(!tools.iter().any(|t| t == "todo_write"), "{tools:?}");
        }
        // Its modules stay requireable.
        let list: bool = loaded
            .host
            .lua()
            .load("return type(require('rb.todo.list')) == 'table'")
            .eval()
            .unwrap();
        assert!(list);
    }
}

/// todo needs ui only when ui is there: the session side of it, the tool,
/// works without the UI.
#[test]
fn turning_ui_off_keeps_todo_write() {
    let loaded = load_kind(
        VmKind::Session,
        &discovery_with(&scratch()),
        &scratch(),
        "rb.opt.ui.enabled = false",
    );
    assert!(loaded.init_errors.is_empty(), "{:?}", loaded.init_errors);
    assert!(!loaded.set.get("ui").unwrap().info.enabled);
    let todo = &loaded.set.get("todo").unwrap().info;
    assert!(todo.enabled, "{:?}", todo.disabled_reason);
    let tools: Vec<String> = loaded
        .host
        .tool_registry()
        .overlay()
        .add
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    assert!(tools.iter().any(|t| t == "todo_write"), "{tools:?}");
}

#[test]
fn rb_namespaces_lazy_load_runtime_modules_and_fields_win() {
    let loaded = load_kind(
        VmKind::Session,
        &discovery_with(&scratch()),
        &scratch(),
        r#"read_only = rb.permissions.read_only_shell
           same = read_only == require("rb.permissions.read_only_shell")
           catalog = type(rb.agents.catalog)
           list = type(rb.todo.list)
           missing = rb.permissions.no_such_module == nil
           field = type(rb.permissions.get_mode)"#,
    );
    assert!(loaded.init_errors.is_empty(), "{:?}", loaded.init_errors);
    let host = &loaded.host;
    assert!(global::<bool>(host, "same"), "the module require hands out");
    assert_eq!(global::<String>(host, "catalog"), "table");
    assert_eq!(
        global::<String>(host, "list"),
        "table",
        "a module directory"
    );
    assert!(
        global::<bool>(host, "missing"),
        "a missing module stays nil"
    );
    assert_eq!(
        global::<String>(host, "field"),
        "function",
        "Rust fields win"
    );
}
