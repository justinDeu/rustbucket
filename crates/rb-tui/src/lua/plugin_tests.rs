//! The UI VM's plugins: the order of plugins 2.4, options, the rebuild after
//! `rb.plugin.disable`, and what a missing or failing plugin costs.

use super::test_support::sources;
use super::*;
use std::path::Path;

pub(super) fn write(dir: &Path, rel: &str, text: &str) {
    let path = dir.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

/// A temp directory that goes with the test. It derefs to its path.
pub(super) struct Scratch(tempfile::TempDir);

impl std::ops::Deref for Scratch {
    type Target = Path;

    fn deref(&self) -> &Path {
        self.0.path()
    }
}

impl AsRef<Path> for Scratch {
    fn as_ref(&self) -> &Path {
        self.0.path()
    }
}

pub(super) fn scratch() -> Scratch {
    Scratch(tempfile::tempdir().unwrap())
}

/// A plugin the session was opened with, from the directory `dir`.
pub(super) fn session_plugin(dir: &Path, name: &str, opts: serde_json::Value) -> UiPlugin {
    let info: rb_schema::plugin::PluginInfo = serde_json::from_value(serde_json::json!({
        "name": name,
        "version": "1.0.0",
        "origin": { "kind": "session" },
        "root": dir.to_string_lossy(),
        "enabled": true,
        "halves": { "ui": true },
        "opts": opts,
    }))
    .unwrap();
    UiPlugin {
        info,
        root: rb_lua::PluginRoot::Dir(dir.to_path_buf()),
    }
}

pub(super) fn bundled() -> Vec<UiPlugin> {
    sources(Path::new("")).bundled()
}

fn global<T: mlua::FromLua>(host: &UiLuaHost, name: &str) -> T {
    host.lua.globals().get(name).expect(name)
}

/// Load `plugins`. The sets these tests build carry no keymap, so the freeze's
/// warning about modes with no way out is left out of the problems: the tests
/// are about the problems their plugins cause.
pub(super) fn load_plan(plugins: &[UiPlugin], config: &Path) -> UiLoaded {
    let mut loaded = load(&UiLoadPlan::local(plugins, config)).expect("load");
    loaded
        .problems
        .retain(|p| !p.message.starts_with("keymap: no key quits"));
    loaded
}

#[test]
fn spec_opts_reach_setup_and_a_bad_value_keeps_the_default() {
    let plugin_dir = scratch();
    let gone_dir = scratch();
    let config = scratch();
    write(
        &plugin_dir,
        "plugin.json",
        r#"{"config":{
        "n":{"type":"integer","min":1,"max":9},
        "tags":{"type":"list"}, "optional":{"type":"string"}
    }}"#,
    );
    write(
        &plugin_dir,
        "ui/a.lua",
        "rb.plugin.setup(function(o) seen_n=o.n; seen_tags=#o.tags; cleared=o.optional==nil end)",
    );
    write(&gone_dir, "ui/a.lua", "ghost=true");
    let plugins = vec![
        session_plugin(
            &plugin_dir,
            "configured",
            serde_json::json!({"n":1,"tags":["default"],"optional":"present"}),
        ),
        session_plugin(&gone_dir, "gone", serde_json::json!({})),
    ];
    write(
        &config,
        "lua/specs/mine.lua",
        "return { 'configured', opts = { n = 7, tags = rb.json.array({}) } }",
    );
    write(
        &config,
        "init.lua",
        r#"rb.plugins.setup({ spec = {
            { import = 'specs' },
            { 'configured', opts = { optional = rb.json.null } },
            { 'gone', enabled = false },
        } })"#,
    );
    let loaded = load_plan(&plugins, &config);
    assert_eq!(global::<i64>(&loaded.host, "seen_n"), 7);
    assert_eq!(global::<i64>(&loaded.host, "seen_tags"), 0);
    assert!(global::<bool>(&loaded.host, "cleared"));
    assert!(matches!(
        global::<mlua::Value>(&loaded.host, "ghost"),
        mlua::Value::Nil
    ));
    assert_eq!(loaded.plugins.len(), 1);
    assert!(loaded.problems.is_empty(), "{:?}", loaded.problems);

    for (bad, key) in [("n = 99", "n"), ("unknown = true", "unknown")] {
        write(
            &config,
            "init.lua",
            &format!("rb.plugins.setup({{ spec = {{ {{ 'configured', opts = {{ {bad} }} }} }} }})"),
        );
        let loaded = load_plan(&plugins, &config);
        assert_eq!(global::<i64>(&loaded.host, "seen_n"), 1, "{bad}");
        assert!(
            loaded
                .problems
                .iter()
                .any(|p| p.plugin.as_deref() == Some("configured") && p.message.contains(key)),
            "{bad}: {:?}",
            loaded.problems
        );
    }
}

#[test]
fn the_bundled_ui_plugins_come_dependencies_first() {
    let names: Vec<String> = bundled().iter().map(|p| p.name().to_string()).collect();
    assert_eq!(
        names,
        [
            "themes",
            "kit",
            "msg",
            "ui",
            "dictation",
            "goal",
            "health",
            "notify",
            "suggestions",
            "update-ui",
            "usage-status",
            "util",
            "git",
            "teams-ui",
            "todo",
            "vim"
        ]
    );
}

#[test]
fn a_users_module_ranks_above_a_plugins_of_the_same_name() {
    let config = scratch();
    write(
        &config,
        "lua/rb/ui/tool_labels.lua",
        "return { mine = true }",
    );
    let loaded = load_plan(&bundled(), &config);
    let mine: bool = loaded
        .host
        .lua
        .load("return require('rb.ui.tool_labels').mine")
        .eval()
        .unwrap();
    assert!(mine);
    assert!(loaded.problems.is_empty(), "{:?}", loaded.problems);
}

#[test]
fn a_plugin_that_fails_costs_only_itself() {
    let broken = scratch();
    write(&broken, "ui/a.lua", r#"error("boom")"#);
    write(&broken, "ui/b.lua", "ran_b = true");
    let fine = scratch();
    write(&fine, "ui/a.lua", "ran_fine = true");
    let plugins = [
        session_plugin(&broken, "broken", serde_json::json!({})),
        session_plugin(&fine, "fine", serde_json::json!({})),
    ];
    let loaded = load_plan(&plugins, &scratch());
    assert!(global::<bool>(&loaded.host, "ran_fine"));
    assert!(
        loaded
            .host
            .lua
            .globals()
            .get::<Option<bool>>("ran_b")
            .unwrap()
            .is_none()
    );
    assert_eq!(loaded.problems.len(), 1, "{:?}", loaded.problems);
    let problem = &loaded.problems[0];
    assert!(
        problem.error && problem.message.contains("boom"),
        "{problem:?}"
    );
    assert_eq!(problem.plugin.as_deref(), Some("broken"));
    assert_eq!(problem.file.as_deref(), Some("ui/a.lua"));
}

#[test]
fn an_error_on_line_five_of_the_users_init_lua_is_a_problem_and_the_ui_loads_with_what_ran() {
    let config = scratch();
    write(
        &config,
        "init.lua",
        "ran_1 = true\nran_2 = true\nran_3 = true\nran_4 = true\nerror('boom')\nran_after = true",
    );
    let loaded = load(&UiLoadPlan::local(&bundled(), &config)).expect("the UI still loads");
    for name in ["ran_1", "ran_2", "ran_3", "ran_4"] {
        assert!(global::<bool>(&loaded.host, name), "{name}");
    }
    assert!(
        loaded
            .host
            .lua
            .globals()
            .get::<Option<bool>>("ran_after")
            .unwrap()
            .is_none(),
        "the file stopped at the error"
    );
    let problem = loaded
        .problems
        .iter()
        .find(|p| p.error && p.message.contains("boom"))
        .unwrap_or_else(|| panic!("{:?}", loaded.problems));
    assert!(problem.message.contains("init.lua:5"), "{problem:?}");
    assert!(problem.message.contains("stack traceback"), "{problem:?}");
    assert!(
        loaded.plugins.iter().any(|p| p.name() == "ui"),
        "the plugins load after a broken file"
    );

    // A syntax error is a problem that names the file.
    write(&config, "init.lua", "this is not lua ;;;");
    let loaded = load(&UiLoadPlan::local(&bundled(), &config)).expect("loads");
    assert!(
        loaded
            .problems
            .iter()
            .any(|p| p.error && p.message.contains("init.lua"))
    );
}

#[test]
fn a_failing_plugin_leaves_the_other_plugins_and_the_users_config_loaded() {
    let bad = scratch();
    write(&bad, "ui/a.lua", "error('plugin boom')");
    let good = scratch();
    write(&good, "ui/a.lua", "good_ran = true");
    let mut plugins = bundled();
    plugins.push(session_plugin(&bad, "bad", serde_json::json!({})));
    plugins.push(session_plugin(&good, "good", serde_json::json!({})));
    let config = scratch();
    write(&config, "init.lua", "user_ran = true");
    let loaded =
        load(&UiLoadPlan::local(&plugins, &config)).expect("a plugin never fails the build");
    assert!(global::<bool>(&loaded.host, "user_ran"));
    assert!(global::<bool>(&loaded.host, "good_ran"));
    assert!(
        loaded
            .host
            .registries
            .panels
            .lock()
            .unwrap()
            .contains("transcript"),
        "ui loaded"
    );
    let problem = loaded
        .problems
        .iter()
        .find(|p| p.error && p.plugin.as_deref() == Some("bad"))
        .unwrap_or_else(|| panic!("{:?}", loaded.problems));
    assert!(problem.message.contains("plugin boom"), "{problem:?}");
}

#[test]
fn turning_the_ui_component_off_drops_the_runtime_that_needs_it_quietly() {
    let config = scratch();
    write(&config, "init.lua", "rb.opt.ui.enabled = false");
    let loaded = load_plan(&bundled(), &config);
    let names: Vec<&str> = loaded.plugins.iter().map(|p| p.name()).collect();
    assert_eq!(
        names,
        [
            "themes", "kit", "msg", "ui", "goal", "health", "util", "todo"
        ],
        "teams-ui and usage-status need ui, goal, todo, health, kit, msg and util do not; git and \
         dictation are not named. With no other UI plugin, ui stays where it loads"
    );
    let plugins: Vec<Option<&str>> = loaded
        .problems
        .iter()
        .map(|p| p.plugin.as_deref())
        .collect();
    assert_eq!(plugins, [Some("ui")], "{:?}", loaded.problems);
}

#[test]
fn a_spec_that_names_the_runtime_is_an_error_and_the_component_loads_anyway() {
    let config = scratch();
    write(
        &config,
        "init.lua",
        "rb.plugins.setup({ spec = { { 'todo', enabled = false }, 'git' } })\nafter_spec = true",
    );
    let loaded = load_plan(&bundled(), &config);
    let names: Vec<&str> = loaded.plugins.iter().map(|p| p.name()).collect();
    assert!(names.contains(&"todo"), "{names:?}");
    assert!(names.contains(&"git"), "{names:?}");
    let errors: Vec<&str> = loaded
        .problems
        .iter()
        .filter(|p| p.error)
        .map(|p| p.message.as_str())
        .collect();
    assert_eq!(
        errors,
        ["rb.plugins.setup: todo is part of the runtime: set rb.opt.todo.enabled = false"]
    );
    assert!(global::<bool>(&loaded.host, "after_spec"));
}

#[test]
fn a_plugin_named_like_a_component_replaces_it_and_a_spec_may_name_it() {
    let config = scratch();
    let mine = config.join("plugins/todo");
    write(&mine, "ui/a.lua", "mine = true");
    write(
        &config,
        "init.lua",
        r#"rb.plugins.setup({ spec = { { "todo", config = function() configured = true end },
                                        "ui-default" } })"#,
    );
    let mut plugins: Vec<UiPlugin> = bundled()
        .into_iter()
        .filter(|p| p.name() != "todo")
        .collect();
    plugins.push(session_plugin(&mine, "todo", serde_json::json!({})));
    let loaded = load_plan(&plugins, &config);
    let errors: Vec<&str> = loaded
        .problems
        .iter()
        .filter(|p| p.error)
        .map(|p| p.message.as_str())
        .collect();
    assert_eq!(
        errors,
        ["rb.plugins.setup: ui-default is the runtime's ui: configure it with rb.opt.ui"]
    );
    assert!(
        global::<bool>(&loaded.host, "mine"),
        "the replacement loads"
    );
    assert!(
        global::<bool>(&loaded.host, "configured"),
        "its spec entry stands"
    );
}

#[test]
fn a_spec_entry_for_a_component_the_runtime_won_is_an_error() {
    let config = scratch();
    write(
        &config,
        "init.lua",
        r#"rb.plugins.setup({ spec = { { "todo", config = function() configured = true end } } })"#,
    );
    // The daemon's set: its runtime todo won over a user plugin of the name
    // whose manifest did not read, which is listed, off.
    let broken: rb_schema::plugin::PluginInfo = serde_json::from_value(serde_json::json!({
        "name": "todo", "version": "0.0.0", "origin": { "kind": "user" },
        "root": config.join("plugins/todo").to_string_lossy(), "enabled": false,
        "halves": { "ui": true },
    }))
    .unwrap();
    let plugins = bundled();
    let mut infos: Vec<_> = plugins.iter().map(|p| p.info.clone()).collect();
    infos.push(broken);
    let build = UiBuild {
        infos,
        project: None,
        authority: SetAuthority::Daemon,
    };
    let loaded = load(&UiLoadPlan {
        plugins: &plugins,
        config_dir: &config,
        build: &build,
    })
    .unwrap();
    let errors: Vec<&str> = loaded
        .problems
        .iter()
        .filter(|p| p.error)
        .map(|p| p.message.as_str())
        .collect();
    assert_eq!(
        errors,
        ["rb.plugins.setup: todo is part of the runtime: set rb.opt.todo.enabled = false"]
    );
    assert!(
        loaded
            .host
            .lua
            .globals()
            .get::<mlua::Value>("configured")
            .unwrap()
            .is_nil(),
        "the entry did not reach the runtime's todo"
    );
}

#[test]
fn a_config_lua_ui_directory_is_a_warning_naming_lua_rb_ui() {
    let config = scratch();
    write(&config, "lua/ui/welcome.lua", "return {}");
    let loaded = load_plan(&bundled(), &config);
    let warning = loaded
        .problems
        .iter()
        .find(|p| p.message.contains("the ui modules moved"))
        .unwrap_or_else(|| panic!("{:?}", loaded.problems));
    assert!(!warning.error);
    let new = config.join("lua").join("rb").join("ui");
    assert!(
        warning.message.contains(&new.display().to_string()),
        "{}",
        warning.message
    );
    let error: String = loaded
        .host
        .lua
        .load("local ok, err = pcall(require, 'ui.statusline') return tostring(err)")
        .eval()
        .unwrap();
    assert!(
        error.contains("the ui modules moved: require('rb.ui.statusline')"),
        "{error}"
    );
}

/// Call global `function` of `host` from the host, as a render or a
/// callback does, and return who the call is attributed to.
fn owner_of_later_call(host: &UiLuaHost, function: &str) -> String {
    let lua = &host.lua;
    let whoami = lua
        .create_function(|lua, ()| Ok(rb_lua::attribution::effective(lua).owner.key()))
        .unwrap();
    lua.globals().set("whoami", whoami).unwrap();
    let later: mlua::Function = lua.globals().get(function).expect(function);
    host.vm
        .with_root(rb_lua::Root::host("render"), || later.call::<String>(()))
        .unwrap()
}

#[test]
fn a_function_of_an_init_file_called_later_is_the_users_or_the_projects() {
    let config = scratch();
    write(
        &config,
        "init.lua",
        "function later_user() return whoami() end",
    );
    let files = project(&[(
        ".rustbucket/init.lua",
        "function later_project() return whoami() end",
    )]);
    let loaded = load_with(&bundled(), &config, Some(files));
    assert_eq!(owner_of_later_call(&loaded.host, "later_user"), "user");
    assert_eq!(
        owner_of_later_call(&loaded.host, "later_project"),
        "project"
    );
}

#[test]
fn a_ui_plugins_module_function_called_later_is_the_plugins() {
    let config = scratch();
    let mine = config.join("plugins/mine");
    write(
        &mine,
        "lua/mine/mod.lua",
        "local M = {} function M.who() return whoami() end return M",
    );
    write(&mine, "ui/a.lua", "later_plugin = require('mine.mod').who");
    let mut plugins = bundled();
    plugins.push(session_plugin(&mine, "mine", serde_json::json!({})));
    let loaded = load_plan(&plugins, &config);
    assert!(loaded.problems.is_empty(), "{:?}", loaded.problems);
    assert_eq!(
        owner_of_later_call(&loaded.host, "later_plugin"),
        "plugin:mine"
    );
}

#[test]
fn enabled_false_turns_a_component_off_in_the_ui_vm() {
    let config = scratch();
    write(&config, "init.lua", "rb.opt.todo.enabled = false");
    let loaded = load_plan(&bundled(), &config);
    assert!(loaded.problems.is_empty(), "{:?}", loaded.problems);
    assert!(!loaded.plugins.iter().any(|p| p.name() == "todo"));
    assert!(loaded.plugins.iter().any(|p| p.name() == "ui"));
}

#[test]
fn turning_ui_off_with_no_layout_elsewhere_keeps_it_and_says_a_replacement_is_needed() {
    let config = scratch();
    write(&config, "init.lua", "rb.opt.ui.enabled = false");
    let loaded = load_plan(&bundled(), &config);
    let names: Vec<&str> = loaded.plugins.iter().map(|p| p.name()).collect();
    assert!(names.contains(&"ui"), "{names:?}");
    assert!(
        names.contains(&"todo"),
        "todo needs ui only if it is there: {names:?}"
    );
    let error = loaded
        .problems
        .iter()
        .find(|p| p.error && p.plugin.as_deref() == Some("ui"))
        .unwrap_or_else(|| panic!("{:?}", loaded.problems));
    assert!(
        error.message.contains("needs a replacement UI plugin"),
        "{}",
        error.message
    );
    let layouts = loaded.host.registries.layouts.lock().unwrap();
    assert!(layouts.get("default").is_some(), "the screen is laid out");
}

/// A session plugin `screen` that declares `panels`: one that may lay the
/// screen out in the ui component's place.
fn screen_plugin(dir: &Path, panels: &[&str]) -> UiPlugin {
    let mut plugin = session_plugin(dir, "screen", serde_json::json!({}));
    plugin.info.panels = panels.iter().map(|p| p.to_string()).collect();
    plugin
}

#[test]
fn turning_ui_off_beside_a_ui_plugin_with_no_panels_keeps_ui_where_it_loads() {
    let config = scratch();
    let mine = config.join("plugins/keys");
    write(&mine, "ui/a.lua", "keys_ran = true");
    write(&config, "init.lua", "rb.opt.ui.enabled = false");
    let mut plugins = bundled();
    plugins.push(session_plugin(&mine, "keys", serde_json::json!({})));
    let loaded = load_plan(&plugins, &config);
    assert!(global::<bool>(&loaded.host, "keys_ran"));
    let names: Vec<&str> = loaded.plugins.iter().map(|p| p.name()).collect();
    assert_eq!(
        names,
        [
            "themes", "kit", "msg", "ui", "goal", "health", "util", "todo", "keys"
        ]
    );
    let plugins: Vec<Option<&str>> = loaded
        .problems
        .iter()
        .map(|p| p.plugin.as_deref())
        .collect();
    assert_eq!(plugins, [Some("ui")], "{:?}", loaded.problems);
}

/// The daemon's set where a user's plugin `ui` replaced the runtime's,
/// on or off.
fn replaced_ui_set(config: &Path, on: bool) -> (Vec<UiPlugin>, UiBuild) {
    write(&config.join("plugins/ui"), "ui/a.lua", "mine_ran = true");
    let mut infos: Vec<rb_schema::plugin::PluginInfo> = bundled()
        .into_iter()
        .filter(|p| p.name() != "ui")
        .map(|p| p.info)
        .collect();
    let mine: rb_schema::plugin::PluginInfo = serde_json::from_value(serde_json::json!({
        "name": "ui", "version": "1.0.0", "origin": { "kind": "user" },
        "root": config.join("plugins/ui").to_string_lossy(), "enabled": on,
        "halves": { "ui": true },
    }))
    .unwrap();
    infos.insert(1, mine);
    let (plugins, problems) = sources(config).resolve(&infos);
    assert!(problems.is_empty(), "{problems:?}");
    let build = UiBuild {
        infos,
        project: None,
        authority: SetAuthority::Daemon,
    };
    (plugins, build)
}

#[test]
fn a_replacement_ui_turned_off_falls_back_to_the_runtimes_and_says_so() {
    let config = scratch();
    write(&config, "init.lua", "rb.opt.ui.enabled = false");
    let (plugins, build) = replaced_ui_set(&config, false);
    let loaded = load(&UiLoadPlan {
        plugins: &plugins,
        config_dir: &config,
        build: &build,
    })
    .unwrap();
    let ui = loaded
        .plugins
        .iter()
        .find(|p| p.name() == "ui")
        .expect("ui");
    assert!(ui.info.origin.is_runtime());
    assert!(
        loaded
            .problems
            .iter()
            .any(|p| p.error && p.message.contains("needs a replacement UI plugin")),
        "{:?}",
        loaded.problems
    );
    assert!(
        loaded
            .host
            .registries
            .layouts
            .lock()
            .unwrap()
            .get("default")
            .is_some(),
        "the screen is laid out"
    );
    assert!(
        rb_lua::plugin_api::PluginApi::of(&loaded.host.lua)
            .opts("ui")
            .is_some(),
        "the kept ui is a known plugin"
    );

    // On, the replacement is the UI and the runtime's stands by.
    let config = scratch();
    let (plugins, build) = replaced_ui_set(&config, true);
    let loaded = load(&UiLoadPlan {
        plugins: &plugins,
        config_dir: &config,
        build: &build,
    })
    .unwrap();
    assert!(global::<bool>(&loaded.host, "mine_ran"));
    let uis: Vec<bool> = loaded
        .plugins
        .iter()
        .filter(|p| p.name() == "ui")
        .map(|p| p.info.origin.is_runtime())
        .collect();
    assert_eq!(uis, [false], "only the replacement");
    assert!(
        !loaded
            .problems
            .iter()
            .any(|p| p.message.contains("replacement UI plugin")),
        "{:?}",
        loaded.problems
    );
}

#[test]
fn turning_ui_off_beside_a_plugin_that_lays_the_screen_out_leaves_it_off() {
    let config = scratch();
    let mine = config.join("plugins/screen");
    write(
        &mine,
        "ui/a.lua",
        r#"rb.ui.panel.register('only', { render = function() return 'only' end })
           rb.ui.layout.register('mine', { root = { direction = 'vertical', children = {
             { panel = 'only', grow = 1 },
           } } })
           rb.ui.layout.activate('mine')"#,
    );
    write(&config, "init.lua", "rb.opt.ui.enabled = false");
    let mut plugins = bundled();
    plugins.push(screen_plugin(&mine, &["only"]));
    let loaded = load_plan(&plugins, &config);
    let names: Vec<&str> = loaded.plugins.iter().map(|p| p.name()).collect();
    assert!(names.contains(&"goal"), "{:?}", loaded.problems);
    assert!(
        !loaded
            .problems
            .iter()
            .any(|p| p.plugin.as_deref() == Some("goal")),
        "{:?}",
        loaded.problems
    );
    assert!(!names.contains(&"ui"), "{names:?}");
    assert!(
        !loaded
            .problems
            .iter()
            .any(|p| p.message.contains("replacement UI plugin")),
        "{:?}",
        loaded.problems
    );
}

#[test]
fn turning_ui_off_beside_a_plugin_that_lays_nothing_out_loads_ui_after_all() {
    let config = scratch();
    let mine = config.join("plugins/screen");
    write(&mine, "ui/a.lua", "screen_ran = true");
    write(&config, "init.lua", "rb.opt.ui.enabled = false");
    let mut plugins = bundled();
    plugins.push(screen_plugin(&mine, &["only"]));
    let loaded = load_plan(&plugins, &config);
    assert!(global::<bool>(&loaded.host, "screen_ran"));
    assert!(loaded.plugins.iter().any(|p| p.name() == "ui"));
    assert!(
        loaded
            .problems
            .iter()
            .any(|p| p.error && p.message.contains("needs a replacement UI plugin")),
        "{:?}",
        loaded.problems
    );
    let layouts = loaded.host.registries.layouts.lock().unwrap();
    assert!(layouts.get("default").is_some());
}

/// The daemon's set, as the handshake brings it, for the bundled plugins:
/// each with its options, `edit` changing what the daemon reported.
fn daemon_set(edit: impl Fn(&mut rb_schema::plugin::PluginInfo)) -> (Vec<UiPlugin>, UiBuild) {
    let mut infos: Vec<rb_schema::plugin::PluginInfo> = bundled()
        .into_iter()
        .map(|p| {
            let mut info = p.info;
            if let Some(component) = rb_lua::config_runtime::component(&info.name) {
                info.opts =
                    serde_json::Value::Object(rb_lua::config_runtime::default_options(component));
            }
            info
        })
        .collect();
    for info in &mut infos {
        edit(info);
    }
    let (plugins, problems) = sources(Path::new("")).resolve(&infos);
    assert!(problems.is_empty(), "{problems:?}");
    let build = UiBuild {
        infos,
        project: None,
        authority: SetAuthority::Daemon,
    };
    (plugins, build)
}

#[test]
fn under_the_daemon_a_ui_only_option_takes_the_ui_vms_value_and_another_is_reported() {
    let config = scratch();
    write(
        &config,
        "init.lua",
        r#"if rb.vm.kind == "ui" then
             rb.opt.ui.group_agent_calls = true
             rb.opt.todo.tool = false
           end"#,
    );
    let (plugins, build) = daemon_set(|_| {});
    let loaded = load(&UiLoadPlan {
        plugins: &plugins,
        config_dir: &config,
        build: &build,
    })
    .unwrap();
    let ui = loaded.plugins.iter().find(|p| p.name() == "ui").unwrap();
    assert_eq!(ui.info.opts["group_agent_calls"], true);
    let todo = loaded.plugins.iter().find(|p| p.name() == "todo").unwrap();
    assert_eq!(todo.info.opts["tool"], true, "the daemon's stands");
    assert!(
        loaded
            .problems
            .iter()
            .any(|p| p.plugin.as_deref() == Some("todo") && p.message.contains("differ")),
        "{:?}",
        loaded.problems
    );
}

#[test]
fn under_the_daemon_a_component_that_is_off_keeps_its_modules_on_the_path() {
    let config = scratch();
    write(
        &config,
        "init.lua",
        r#"found = require("rb.todo.list") ~= nil and rb.todo.list ~= nil"#,
    );
    let (plugins, build) = daemon_set(|info| {
        if info.name == "todo" {
            info.enabled = false;
        }
    });
    assert!(plugins.iter().any(|p| p.name() == "todo"), "it comes along");
    let loaded = load(&UiLoadPlan {
        plugins: &plugins,
        config_dir: &config,
        build: &build,
    })
    .unwrap();
    assert!(
        !loaded.plugins.iter().any(|p| p.name() == "todo"),
        "it does not run"
    );
    assert!(
        global::<bool>(&loaded.host, "found"),
        "{:?}",
        loaded.problems
    );
}

#[test]
fn rb_ui_reaches_runtime_modules_without_a_require_and_a_user_module_wins() {
    let config = scratch();
    write(
        &config,
        "init.lua",
        r#"welcome = rb.ui.welcome
           same = welcome == require("rb.ui.welcome")
           mine = rb.ui.tool_labels.mine == true
           nothing = rb.ui.no_such_module == nil
           require("rb.ui.welcome").patched = true"#,
    );
    write(
        &config,
        "lua/rb/ui/tool_labels.lua",
        "return { mine = true }",
    );
    let loaded = load_plan(&bundled(), &config);
    assert!(loaded.problems.is_empty(), "{:?}", loaded.problems);
    assert!(
        global::<bool>(&loaded.host, "same"),
        "rb.ui.welcome lazy-loads"
    );
    assert!(
        global::<bool>(&loaded.host, "mine"),
        "the user's file replaces the module"
    );
    assert!(global::<bool>(&loaded.host, "nothing"));
    let patched: bool = loaded
        .host
        .lua
        .load("return require('rb.ui.welcome').patched == true")
        .eval()
        .unwrap();
    assert!(patched, "the user patches the runtime's module table");
}

#[test]
fn team_todo_and_agent_panels_are_available_but_absent_from_shipped_layouts() {
    let with = load_plan(&bundled(), &scratch());
    with.host
        .validate_registries()
        .expect("the full set validates");
    let default = |host: &UiLuaHost| {
        format!(
            "{:?}",
            host.registries
                .layouts
                .lock()
                .unwrap()
                .get("default")
                .unwrap()
        )
    };
    {
        let layouts = with.host.registries.layouts.lock().unwrap();
        assert!(layouts.get("dashboard").is_none());
        let spec = format!("{:?}", layouts.get("default").unwrap());
        for panel in [
            "team_messages",
            "run_progress",
            "pipeline_progress",
            "shared_context",
            "agents",
        ] {
            assert!(!spec.contains(panel), "default includes {panel}: {spec}");
            assert!(with.host.registries.panels.lock().unwrap().contains(panel));
        }
    }

    let config = scratch();
    write(
        &config,
        "init.lua",
        r#"rb.ui.layout.replace("default", { root = { direction = "vertical", children = {
            { direction = "horizontal", grow = 1, children = {
              { panel = "transcript", grow = 1 },
              { panel = "team_messages", width = 38 },
            } },
            { panel = "input", height = 7 },
        } } })"#,
    );
    let custom = load_plan(&bundled(), &config);
    assert!(custom.problems.is_empty(), "{:?}", custom.problems);
    custom
        .host
        .validate_registries()
        .expect("a user layout validates");
    assert!(default(&custom.host).contains("team_messages"));

    let without: Vec<UiPlugin> = bundled()
        .into_iter()
        .filter(|p| p.name() != "teams-ui")
        .collect();
    let loaded = load_plan(&without, &scratch());
    loaded
        .host
        .validate_registries()
        .expect("no layout names a team panel");
    assert!(!default(&loaded.host).contains("team_messages"));
    assert!(
        !loaded
            .host
            .registries
            .panels
            .lock()
            .unwrap()
            .contains("run_progress")
    );
}

#[test]
fn a_plugin_whose_files_are_not_on_this_machine_is_left_out_and_reported() {
    let config = scratch();
    let src = sources(&config);
    let infos: Vec<rb_schema::plugin::PluginInfo> = serde_json::from_value(serde_json::json!([
        { "name": "ui", "version": "1.0.0", "origin": { "kind": "runtime" },
          "root": "runtime:ui", "enabled": true, "halves": { "ui": true } },
        { "name": "mine", "version": "1.0.0", "origin": { "kind": "user" },
          "root": "/elsewhere/plugins/mine", "enabled": true, "halves": { "ui": true } },
        { "name": "off", "version": "1.0.0", "origin": { "kind": "bundled" },
          "root": "bundled:off", "enabled": false, "halves": { "ui": true } },
        { "name": "daemon-only", "version": "1.0.0", "origin": { "kind": "bundled" },
          "root": "bundled:daemon-only", "enabled": true, "halves": { "session": true } },
    ]))
    .unwrap();
    let (plugins, problems) = src.resolve(&infos);
    let names: Vec<&str> = plugins.iter().map(|p| p.name()).collect();
    assert_eq!(names, ["ui"]);
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert_eq!(problems[0].plugin.as_deref(), Some("mine"));

    // The user's plugin is found in this machine's config directory.
    write(&config, "plugins/mine/ui/a.lua", "");
    let (plugins, problems) = src.resolve(&infos);
    let names: Vec<&str> = plugins.iter().map(|p| p.name()).collect();
    assert_eq!(names, ["ui", "mine"]);
    assert!(problems.is_empty(), "{problems:?}");
}

#[test]
fn equal_sets_have_equal_keys_and_an_option_changes_the_key() {
    let a = bundled();
    let mut b = bundled();
    assert_eq!(plugin_set_key(&a), plugin_set_key(&b));
    b[0].info.opts = serde_json::json!({ "default": "nord" });
    assert_ne!(plugin_set_key(&a), plugin_set_key(&b));
    b.pop();
    assert_ne!(plugin_set_key(&a), plugin_set_key(&b));
}

/// The plugins of `bundled()` with `opts` as the daemon reports them for
/// `name`, which is how the daemon's options arrive.
fn with_daemon_opts(name: &str, opts: serde_json::Value) -> Vec<UiPlugin> {
    let mut plugins = bundled();
    for plugin in &mut plugins {
        if plugin.name() == name {
            plugin.info.opts = opts.clone();
        }
    }
    plugins
}

fn dictation_mode(host: &UiLuaHost) -> String {
    host.registries
        .dictation
        .lock()
        .unwrap()
        .config()
        .mode
        .clone()
}

fn active_theme(host: &UiLuaHost) -> Option<String> {
    host.registries
        .themes
        .lock()
        .unwrap()
        .active_id()
        .map(str::to_string)
}

// Regression: setup tested its options with `next`, which does not see
// through the read-only view, so no option ever reached `rb.dictation.setup`.
#[test]
fn a_dictation_option_reaches_rb_dictation_setup_from_every_source() {
    // dictation is a plugin: it loads when the spec names it.
    let named = scratch();
    write(
        &named,
        "init.lua",
        r#"rb.plugins.setup({ spec = { "dictation" } })"#,
    );
    let loaded = load_plan(
        &with_daemon_opts("dictation", serde_json::json!({ "mode": "toggle" })),
        &named,
    );
    assert_eq!(
        dictation_mode(&loaded.host),
        "toggle",
        "the daemon's options"
    );
    assert!(loaded.problems.is_empty(), "{:?}", loaded.problems);

    let config = scratch();
    write(
        &config,
        "init.lua",
        r#"rb.plugins.setup({ spec = { { "dictation", opts = { mode = "toggle", hold_key = "f9" } } } })"#,
    );
    let loaded = load_plan(&bundled(), &config);
    assert_eq!(dictation_mode(&loaded.host), "toggle", "init.lua");
    assert_eq!(
        loaded
            .host
            .registries
            .dictation
            .lock()
            .unwrap()
            .config()
            .hold_key,
        "f9"
    );
    assert!(loaded.problems.is_empty(), "{:?}", loaded.problems);
}

#[test]
fn with_no_dictation_option_the_users_own_setup_stands() {
    let config = scratch();
    write(
        &config,
        "init.lua",
        r#"rb.dictation.setup({ mode = "toggle" })"#,
    );
    let loaded = load_plan(&bundled(), &config);
    assert_eq!(dictation_mode(&loaded.host), "toggle");
    assert_eq!(
        dictation_mode(&load_plan(&bundled(), &scratch()).host),
        "hold"
    );
}

// Regression: the entry script read `default` before `init.lua` had run, so a
// spec `opts` for it never reached the theme in use.
#[test]
fn a_themes_default_configured_from_init_lua_is_the_theme_in_use() {
    let config = scratch();
    write(&config, "init.lua", r#"rb.opt.themes.default = "nord""#);
    let loaded = load_plan(&bundled(), &config);
    assert_eq!(active_theme(&loaded.host).as_deref(), Some("nord"));
    assert!(loaded.problems.is_empty(), "{:?}", loaded.problems);
}

#[test]
fn a_theme_settings_json_saved_wins_over_init_lua() {
    let config = scratch();
    write(&config, "init.lua", r#"rb.opt.themes.default = "nord""#);
    write(
        &config,
        "settings.json",
        r#"{ "opt": { "themes": { "default": "one-light" }, "permissions": { "default_mode": "auto" } } }"#,
    );
    let loaded = load_plan(&bundled(), &config);
    assert_eq!(active_theme(&loaded.host).as_deref(), Some("one-light"));
    assert!(loaded.problems.is_empty(), "{:?}", loaded.problems);
}

#[test]
fn a_theme_init_lua_chose_wins_over_the_default_option() {
    let config = scratch();
    write(&config, "init.lua", "rb.ui.theme.set_theme('one-light')");
    let loaded = load_plan(
        &with_daemon_opts("themes", serde_json::json!({ "default": "nord" })),
        &config,
    );
    assert_eq!(active_theme(&loaded.host).as_deref(), Some("one-light"));
}

// Regression: `set_theme` knew only the themes registered so far.
#[test]
fn set_theme_loads_a_theme_file_nothing_registered_yet() {
    let config = scratch();
    write(
        &config,
        "lua/rb/ui/themes/my_dusk.lua",
        r#"rb.ui.theme.register("my-dusk", { extends = "rustbucket", styles = {} })"#,
    );
    write(&config, "init.lua", "rb.ui.theme.set_theme('my-dusk')");
    let loaded = load_plan(&bundled(), &config);
    assert_eq!(active_theme(&loaded.host).as_deref(), Some("my-dusk"));

    // A file name works as the id too, and the default option can name one.
    write(&config, "init.lua", r#"rb.opt.themes.default = "my_dusk""#);
    let loaded = load_plan(&bundled(), &config);
    assert_eq!(active_theme(&loaded.host).as_deref(), Some("my-dusk"));

    for id in ["nowhere", "../escape", "a.b"] {
        let error = loaded
            .host
            .lua
            .load(format!("rb.ui.theme.set_theme({id:?})"))
            .exec()
            .unwrap_err()
            .to_string();
        assert!(error.contains("not found"), "{id}: {error}");
    }
}

#[test]
fn set_theme_reports_a_theme_file_that_fails() {
    let config = scratch();
    write(&config, "lua/rb/ui/themes/broken.lua", r#"error("boom")"#);
    let loaded = load_plan(&bundled(), &config);
    let error = loaded
        .host
        .lua
        .load(r#"rb.ui.theme.set_theme("broken")"#)
        .exec()
        .unwrap_err()
        .to_string();
    assert!(error.contains("boom"), "{error}");
}

// The user's file runs before any plugin, so a plugin reads the options the
// user gave it while its own scripts load, not only in setup.
#[test]
fn a_plugin_reads_the_users_options_while_it_loads() {
    let early = scratch();
    write(
        &early,
        "plugin.json",
        r#"{"config":{"n":{"type":"integer"}}}"#,
    );
    write(&early, "ui/a.lua", "seen = rb.plugin.opts().n");
    let late = scratch();
    write(
        &late,
        "ui/a.lua",
        "rb.plugin.setup(function(opts) seen_late = opts.n + #rb.plugin.opts() end)",
    );
    let plugins = [
        session_plugin(&early, "early", serde_json::json!({ "n": 1 })),
        session_plugin(&late, "late", serde_json::json!({ "n": 2 })),
    ];
    let config = scratch();
    write(
        &config,
        "init.lua",
        "rb.plugins.setup({ spec = { { 'early', opts = { n = 5 } } } })",
    );
    let loaded = load_plan(&plugins, &config);
    assert_eq!(global::<i64>(&loaded.host, "seen"), 5);
    assert_eq!(global::<i64>(&loaded.host, "seen_late"), 2);
    assert!(loaded.problems.is_empty(), "{:?}", loaded.problems);
}

#[test]
fn no_bundled_ui_plugin_reads_its_options_while_loading() {
    let loaded = load_plan(&bundled(), &scratch());
    assert!(loaded.problems.is_empty(), "{:?}", loaded.problems);
}

#[test]
fn a_session_plugin_outranks_a_bundled_default_for_a_key() {
    let dir = scratch();
    write(
        &dir,
        "ui/a.lua",
        r#"
        rb.ui.action.register("mine.toggle", function() end)
        rb.ui.keymap.set("insert", "<C-b>", "mine.toggle")
        "#,
    );
    let mut plugins = bundled();
    plugins.push(session_plugin(&dir, "mine", serde_json::json!({})));
    let loaded = load_plan(&plugins, &scratch());
    let keymaps = loaded.host.registries.keymaps.lock().unwrap();
    let slots = keymaps.slots();
    let slot = slots
        .iter()
        .find(|s| s.key.mode == "insert" && s.key.sequence.notation() == "<C-b>")
        .expect("the slot");
    assert_eq!(slot.winner.key(), "plugin:mine", "{slot:?}");
}

#[test]
fn the_user_outranks_a_plugin_for_every_named_slot_and_the_plugin_keeps_running() {
    let dir = scratch();
    write(
        &dir,
        "ui/a.lua",
        r#"
        rb.ui.action.register("mine.act", function() end)
        rb.ui.command.register("mine-cmd", { description = "plugin", run = function() end })
        rb.ui.panel.register("mine_panel", { label = "plugin", render = function() return { kind = "text", text = "p" } end })
        rb.ui.theme.register("mine-theme", { palette = { bg = "black", fg = "white" }, styles = {} })
        rb.ui.statusline.segment("mine_seg", { label = "plugin", render = function() return { text = "p" } end })
        rb.ui.completion.register("mine-src", function() return {} end)
        "#,
    );
    write(&dir, "ui/b.lua", "reached_second_script = true");
    let config = scratch();
    write(
        &config,
        "init.lua",
        r#"
        rb.ui.action.register("mine.act", function() end, { description = "user" })
        rb.ui.command.register("mine-cmd", { description = "user", run = function() end })
        rb.ui.panel.register("mine_panel", { label = "user", render = function() return { kind = "text", text = "u" } end })
        rb.ui.theme.register("mine-theme", { palette = { bg = "black", fg = "white" }, styles = {} })
        rb.ui.statusline.segment("mine_seg", { label = "user", render = function() return { text = "u" } end })
        rb.ui.completion.register("mine-src", function() return {} end)
        "#,
    );
    let plugins = [session_plugin(&dir, "mine", serde_json::json!({}))];
    let loaded = load_plan(&plugins, &config);
    assert!(global::<bool>(&loaded.host, "reached_second_script"));
    let regs = &loaded.host.registries;
    assert_eq!(
        regs.actions
            .lock()
            .unwrap()
            .get("mine.act")
            .unwrap()
            .description,
        "user"
    );
    assert_eq!(
        regs.commands
            .lock()
            .unwrap()
            .get("mine-cmd")
            .unwrap()
            .description,
        "user"
    );
    assert_eq!(
        regs.panels.lock().unwrap().get("mine_panel").unwrap().label,
        "user"
    );
    assert_eq!(
        regs.statusline
            .lock()
            .unwrap()
            .get_segment("mine_seg")
            .unwrap()
            .label,
        "user"
    );
    assert_eq!(
        loaded.host.completion_owner("mine-src").as_deref(),
        Some("user")
    );
    let claims = regs.claims.lock().unwrap();
    for (kind, id) in [
        ("action", "mine.act"),
        ("command", "mine-cmd"),
        ("panel", "mine_panel"),
        ("theme", "mine-theme"),
        ("statusline segment", "mine_seg"),
        ("completion source", "mine-src"),
    ] {
        assert_eq!(
            claims.holder(kind, id),
            Some(&crate::claims::ClaimOwner::User),
            "{kind} {id}"
        );
    }
    let warnings: Vec<String> = loaded
        .problems
        .iter()
        .map(|p| p.message.clone())
        .filter(|m| m.contains("is shadowed by user's"))
        .collect();
    assert_eq!(warnings.len(), 6, "{warnings:?}");
    assert!(
        warnings
            .iter()
            .any(|m| m == "command mine-cmd: plugin:mine's command is shadowed by user's command"),
        "{warnings:?}"
    );
}

#[test]
fn a_lower_rank_plugin_does_not_take_a_slot_from_a_higher_one_whatever_loads_first() {
    let high = scratch();
    let low = scratch();
    for (dir, label) in [(&high, "high"), (&low, "low")] {
        write(
            dir,
            "ui/a.lua",
            &format!(
                r#"rb.ui.command.register("shared", {{ description = "{label}", run = function() end }})"#
            ),
        );
    }
    // A user-origin plugin (rank 1) loads first, a session plugin (rank 3)
    // after: the session plugin takes the command.
    let mut user_info = session_plugin(&low, "low", serde_json::json!({}));
    user_info.info.origin = rb_schema::plugin::PluginOrigin::User;
    let plugins = [
        user_info,
        session_plugin(&high, "high", serde_json::json!({})),
    ];
    let loaded = load_plan(&plugins, &scratch());
    let regs = &loaded.host.registries;
    assert_eq!(
        regs.commands
            .lock()
            .unwrap()
            .get("shared")
            .unwrap()
            .description,
        "high"
    );
    // And the other way round.
    let mut user_info = session_plugin(&low, "low", serde_json::json!({}));
    user_info.info.origin = rb_schema::plugin::PluginOrigin::User;
    let plugins = [
        session_plugin(&high, "high", serde_json::json!({})),
        user_info,
    ];
    let loaded = load_plan(&plugins, &scratch());
    assert_eq!(
        loaded
            .host
            .registries
            .commands
            .lock()
            .unwrap()
            .get("shared")
            .unwrap()
            .description,
        "high"
    );
    assert!(
        loaded.problems.iter().any(|p| p.message
            == "command shared: plugin:low's command is shadowed by plugin:high's command"),
        "{:?}",
        loaded.problems
    );
}

/// A plugin directory with `source` as its `ui/a.lua`, of the given origin.
fn plugin_of(
    origin: rb_schema::plugin::PluginOrigin,
    name: &str,
    dir: &Scratch,
    source: &str,
) -> UiPlugin {
    write(dir, "ui/a.lua", source);
    let mut plugin = session_plugin(dir, name, serde_json::json!({}));
    plugin.info.origin = origin;
    plugin
}

fn command_description(loaded: &UiLoaded, name: &str) -> Option<String> {
    let commands = loaded.host.registries.commands.lock().unwrap();
    commands
        .get(name)
        .filter(|c| c.name == name)
        .map(|c| c.description.clone())
}

#[test]
fn an_alias_that_outranks_a_command_name_takes_it_and_the_displaced_command_goes() {
    use rb_schema::plugin::PluginOrigin::{Session, User};
    let (low, high) = (scratch(), scratch());
    let victim = r#"rb.ui.command.register("short", { description = "victim", aliases = { "victim-alias" }, run = function() end })"#;
    let taker = r#"rb.ui.command.register("long", { description = "taker", aliases = { "short" }, run = function() end })"#;
    for order in [0, 1] {
        let mut plugins = vec![
            plugin_of(User, "victim", &low, victim),
            plugin_of(Session, "taker", &high, taker),
        ];
        if order == 1 {
            plugins.reverse();
        }
        let loaded = load_plan(&plugins, &scratch());
        let commands = loaded.host.registries.commands.lock().unwrap();
        assert_eq!(
            commands.get("short").map(|c| c.description.as_str()),
            Some("taker"),
            "the alias resolves to the command that took it (order {order})"
        );
        assert!(commands.get("victim-alias").is_none(), "{order}");
        drop(commands);
        let claims = loaded.host.registries.claims.lock().unwrap();
        assert!(
            claims.holder("command", "victim-alias").is_none(),
            "{order}"
        );
    }
}

#[test]
fn a_command_that_takes_a_name_drops_the_alias_mapping_and_the_replaced_commands_aliases() {
    use rb_schema::plugin::PluginOrigin::{Session, User};
    let (low, high) = (scratch(), scratch());
    // The user-rank plugin has `old` with alias `short`; the session plugin
    // registers the command `short`, which outranks the alias.
    let alias_holder = r#"rb.ui.command.register("old", { description = "old", aliases = { "short" }, run = function() end })"#;
    let named =
        r#"rb.ui.command.register("short", { description = "named", run = function() end })"#;
    let plugins = [
        plugin_of(User, "old", &low, alias_holder),
        plugin_of(Session, "named", &high, named),
    ];
    let loaded = load_plan(&plugins, &scratch());
    assert_eq!(
        command_description(&loaded, "short").as_deref(),
        Some("named")
    );
    let commands = loaded.host.registries.commands.lock().unwrap();
    assert_eq!(
        commands.get("short").map(|c| c.name.as_str()),
        Some("short"),
        "the name resolves to the command, not to the alias target"
    );
}

#[test]
fn replacing_a_command_frees_the_aliases_it_held() {
    let dir = scratch();
    write(
        &dir,
        "ui/a.lua",
        r#"
        rb.ui.command.register("cmd", { description = "one", aliases = { "c1" }, run = function() end })
        rb.ui.command.register("cmd", { description = "two", aliases = { "c2" }, run = function() end })
        "#,
    );
    let plugins = [session_plugin(&dir, "p", serde_json::json!({}))];
    let loaded = load_plan(&plugins, &scratch());
    let commands = loaded.host.registries.commands.lock().unwrap();
    assert_eq!(
        commands.get("c2").map(|c| c.description.as_str()),
        Some("two")
    );
    assert!(commands.get("c1").is_none());
    drop(commands);
    assert!(
        loaded
            .host
            .registries
            .claims
            .lock()
            .unwrap()
            .holder("command", "c1")
            .is_none()
    );
}

#[test]
fn a_bundled_replace_does_not_beat_a_session_plugin_in_either_load_order() {
    use rb_schema::plugin::PluginOrigin::{Bundled, Session};
    let (a, b) = (scratch(), scratch());
    let session =
        r#"rb.ui.command.register("shared", { description = "session", run = function() end })"#;
    let replace =
        r#"rb.ui.command.replace("shared", { description = "bundled", run = function() end })"#;
    for reversed in [false, true] {
        let mut plugins = vec![
            plugin_of(Session, "mine", &a, session),
            plugin_of(Bundled, "other", &b, replace),
        ];
        if reversed {
            plugins.reverse();
        }
        let loaded = load_plan(&plugins, &scratch());
        assert_eq!(
            command_description(&loaded, "shared").as_deref(),
            Some("session"),
            "reversed: {reversed}"
        );
    }
}

#[test]
fn a_registration_that_fails_after_its_claim_gives_the_slot_back() {
    let dir = scratch();
    write(
        &dir,
        "ui/a.lua",
        r#"
        rb.ui.panel.register("held", { label = "plugin", render = function() return { kind = "text", text = "p" } end })
        rb.ui.command.register("held-cmd", { description = "plugin", during_turn = function() return "run" end, run = function() return "plugin" end })
        "#,
    );
    let config = scratch();
    write(
        &config,
        "init.lua",
        r#"
        assert(not pcall(rb.ui.panel.register, "held", { label = "user", render = function() return { kind = "text", text = "u" } end, prepare = 5 }))
        assert(not pcall(rb.ui.command.register, "held-cmd", { description = "user", during_turn = function() return "queue" end, run = function() return "user" end, args = 5 }))
        "#,
    );
    let plugins = [session_plugin(&dir, "mine", serde_json::json!({}))];
    let loaded = load_plan(&plugins, &config);
    let claims = loaded.host.registries.claims.lock().unwrap();
    for (kind, id) in [("panel", "held"), ("command", "held-cmd")] {
        assert_eq!(
            claims
                .holder(kind, id)
                .map(crate::claims::ClaimOwner::key)
                .as_deref(),
            Some("plugin:mine"),
            "{kind} {id}"
        );
    }
    assert!(claims.shadowed().is_empty(), "{:?}", claims.shadowed());
    drop(claims);
    // The holder's callbacks are the holder's: the failed registration
    // wrote none of them.
    let callbacks = loaded.host.registries.callbacks.lock().unwrap();
    let render: mlua::Table = callbacks
        .call(&loaded.host.lua, "panel.held.render", ())
        .unwrap();
    assert_eq!(render.get::<String>("text").unwrap(), "p");
    let decide: String = callbacks
        .call(&loaded.host.lua, "cmd.held-cmd.during_turn", ())
        .unwrap();
    assert_eq!(decide, "run");
    let run: String = callbacks
        .call(&loaded.host.lua, "command.held-cmd.run", ())
        .unwrap();
    assert_eq!(run, "plugin");
}

#[test]
fn a_taken_alias_leaves_the_command_that_listed_it_and_no_slot_is_freed_by_mistake() {
    use rb_schema::plugin::PluginOrigin::{Bundled, Session};
    let (b, s1, s2) = (scratch(), scratch(), scratch());
    // Bundled `y` has the alias `x`. S1 registers the command `x`, which
    // takes the slot from the alias. S2, of the same rank, replaces `y`
    // with a spec that lists `x` again.
    let bundled = r#"rb.ui.command.register("y", { description = "bundled", aliases = { "x" }, run = function() end })"#;
    let first = r#"rb.ui.command.register("x", { description = "s1", run = function() end })"#;
    let second = r#"rb.ui.command.replace("y", { description = "s2", aliases = { "x" }, run = function() end })"#;
    for reversed in [false, true] {
        let mut plugins = vec![
            plugin_of(Bundled, "base", &b, bundled),
            plugin_of(Session, "s1", &s1, first),
            plugin_of(Session, "s2", &s2, second),
        ];
        if reversed {
            plugins.swap(1, 2);
        }
        let loaded = load_plan(&plugins, &scratch());
        let commands = loaded.host.registries.commands.lock().unwrap();
        let x = commands.get("x").expect("x still resolves");
        if reversed {
            // S2 took the alias slot first; S1's command lost the tie.
            assert_eq!(x.name, "y");
            assert_eq!(x.description, "s2");
        } else {
            assert_eq!(x.name, "x", "S1 keeps its command");
            assert_eq!(x.description, "s1");
            let y = commands.get("y").unwrap();
            assert!(
                y.aliases.is_empty(),
                "y lists only slots it holds: {:?}",
                y.aliases
            );
            assert_eq!(y.description, "s2");
        }
    }
}

#[test]
fn a_session_plugin_that_binds_ctrl_c_is_named_in_a_warning() {
    let dir = scratch();
    write(
        &dir,
        "ui/a.lua",
        r#"rb.ui.keymap.set("normal", "<C-c>", "noop")"#,
    );
    let mut plugins = bundled();
    plugins.push(session_plugin(&dir, "grabby", serde_json::json!({})));
    let config = scratch();
    let mut loaded = load(&UiLoadPlan::local(&plugins, &config)).expect("load");
    let warning = loaded
        .problems
        .drain(..)
        .find(|p| {
            p.message
                .contains("plugin:grabby binds Ctrl+C in normal mode")
        })
        .expect("a warning that names the plugin");
    assert_eq!(warning.plugin.as_deref(), Some("grabby"));
}

#[test]
fn a_bare_clear_from_a_plugin_above_the_bundled_rank_drops_the_defaults_it_outranks() {
    let dir = scratch();
    write(
        &dir,
        "ui/a.lua",
        r#"
        rb.ui.keymap.clear()
        rb.ui.keymap.set("normal", "<C-q>", "quit")
        "#,
    );
    let mut plugins = bundled();
    plugins.push(session_plugin(&dir, "wiper", serde_json::json!({})));
    let loaded = load_plan(&plugins, &scratch());
    let keymaps = loaded.host.registries.keymaps.lock().unwrap();
    let has = |mode: &str, key: &str| {
        let seq = crate::keymap::parse_sequence(key).unwrap();
        matches!(
            keymaps.resolve(mode, None, &seq.0),
            crate::keymap::KeyResolution::Match(_)
        )
    };
    assert!(!has("insert", "enter"), "the bundled insert keys are gone");
    assert!(has("normal", "ctrl-q"), "what the plugin bound after stays");
    assert!(has("search", "esc"), "the modal defaults stay");
}

// --- the project layer, keys, and live options -----------------------------

use rb_schema::plugin::{PluginKey, ProjectConfig};

fn project(files: &[(&str, &str)]) -> ProjectConfig {
    // A root nobody has on disk: the bytes are the only source.
    let root = "/no/such/project";
    ProjectConfig {
        root: root.to_string(),
        trusted: true,
        files: files
            .iter()
            .map(|(path, source)| (format!("{root}/{path}"), source.to_string()))
            .collect(),
    }
}

fn load_with(plugins: &[UiPlugin], config: &Path, project: Option<ProjectConfig>) -> UiLoaded {
    let build = UiBuild {
        infos: Vec::new(),
        project,
        authority: SetAuthority::Local,
    };
    let mut loaded = load(&UiLoadPlan {
        plugins,
        config_dir: config,
        build: &build,
    })
    .expect("load");
    loaded
        .problems
        .retain(|p| !p.message.starts_with("keymap: no key quits"));
    loaded
}

fn mouse_enabled(host: &UiLuaHost) -> bool {
    host.lua
        .load("return rb.ui.mouse.enabled()")
        .eval()
        .unwrap()
}

fn slot_of(host: &UiLuaHost, mode: &str, key: &str) -> crate::keymap::SlotInfo {
    host.registries
        .keymaps
        .lock()
        .unwrap()
        .slots()
        .into_iter()
        .find(|s| s.key.mode == mode && s.key.sequence.notation() == key)
        .unwrap_or_else(|| panic!("no slot for {mode} {key}"))
}

#[test]
fn a_trusted_projects_init_files_run_after_the_users_with_the_full_api() {
    let config = scratch();
    write(
        &config,
        "init.lua",
        "rb.ui.keymap.set('insert', '<F6>', 'show_help')\nuser_ran = true",
    );
    let files = project(&[
        (
            ".rustbucket/init.lua",
            "project_saw_user = user_ran\n\
             local helper = require('helper')\n\
             project_helper = helper.answer\n\
             rb.opt.ui.mouse = { enabled = false }\n\
             rb.ui.keymap.set('insert', '<F6>', 'quit')\n\
             rb.on('turn.start', function() error('another VM owns it') end)",
        ),
        (
            ".rustbucket/init.local.lua",
            "rb.ui.keymap.set('insert', '<F6>', 'noop')",
        ),
        (".rustbucket/lua/helper.lua", "return { answer = 42 }"),
    ]);
    let loaded = load_with(&bundled(), &config, Some(files));
    // The two bindings the local file took the slot from are listed.
    assert!(
        loaded.problems.iter().all(|p| !p.error),
        "{:?}",
        loaded.problems
    );
    assert_eq!(loaded.problems.len(), 2, "{:?}", loaded.problems);
    let host = &loaded.host;
    assert!(
        global::<bool>(host, "project_saw_user"),
        "the user's file ran first"
    );
    assert_eq!(
        global::<i64>(host, "project_helper"),
        42,
        "a module of the trusted bytes"
    );
    assert!(!mouse_enabled(host), "rb.opt.ui in the project applies");
    // Local over project over user, and the losers are listed.
    let slot = slot_of(host, "insert", "<F6>");
    assert_eq!(slot.winner, crate::claims::ClaimOwner::ProjectLocal);
    let shadowed: Vec<_> = slot.shadowed.iter().map(|(o, _)| o.key()).collect();
    assert_eq!(shadowed, ["project", "user"]);
}

#[test]
fn a_project_the_daemon_did_not_trust_runs_nothing_in_the_ui() {
    let config = scratch();
    // The daemon sends no project for an untrusted workspace.
    let loaded = load_with(&bundled(), &config, None);
    assert!(mouse_enabled(&loaded.host));
    assert!(matches!(
        global::<mlua::Value>(&loaded.host, "project_saw_user"),
        mlua::Value::Nil
    ));
}

#[test]
fn an_error_in_a_project_file_is_a_problem_and_the_user_file_still_applied() {
    let config = scratch();
    write(&config, "init.lua", "rb.opt.ui.mouse = { enabled = false }");
    let files = project(&[(".rustbucket/init.lua", "x = 1\nerror('project boom')")]);
    let loaded = load_with(&bundled(), &config, Some(files));
    assert!(!mouse_enabled(&loaded.host));
    let problem = loaded
        .problems
        .iter()
        .find(|p| p.error && p.message.contains("project boom"))
        .unwrap_or_else(|| panic!("{:?}", loaded.problems));
    assert!(
        problem
            .file
            .as_deref()
            .is_some_and(|f| f.ends_with(".rustbucket/init.lua")),
        "{problem:?}"
    );
    assert!(
        problem.message.contains(".rustbucket/init.lua:2"),
        "{problem:?}"
    );
}

/// A plugin that registers the action its manifest keys name.
fn keyed_plugin(dir: &Path, keys: Vec<PluginKey>) -> UiPlugin {
    write(
        dir,
        "ui/a.lua",
        r#"
        -- What the user's keys are by the time the plugin's script runs.
        seen_user_key = #rb.ui.keymap.lookup("insert", "mine.toggle") > 0
        rb.ui.action.register("mine.toggle", function() end)
        "#,
    );
    let mut plugin = session_plugin(dir, "mine", serde_json::json!({}));
    plugin.info.keys = keys;
    plugin
}

fn manifest_key(key: &str) -> PluginKey {
    PluginKey {
        mode: "insert".into(),
        key: key.into(),
        action: "mine.toggle".into(),
        desc: Some("toggle mine".into()),
        context: None,
        layer: None,
        function: false,
    }
}

#[test]
fn a_plugins_manifest_keys_bind_at_the_plugins_rank() {
    let dir = scratch();
    let plugin = keyed_plugin(&dir, vec![manifest_key("<F7>")]);
    let loaded = load_with(&[plugin], &scratch(), None);
    assert!(loaded.problems.is_empty(), "{:?}", loaded.problems);
    let slot = slot_of(&loaded.host, "insert", "<F7>");
    assert_eq!(slot.winner.key(), "plugin:mine");
    assert_eq!(slot.action.as_deref(), Some("mine.toggle"));
    assert_eq!(slot.desc.as_deref(), Some("toggle mine"));
}

#[test]
fn keys_false_drops_the_manifest_keys_and_a_list_replaces_them() {
    let dir = scratch();
    let plugin = keyed_plugin(&dir, vec![manifest_key("<F7>")]);
    let off = scratch();
    write(
        &off,
        "init.lua",
        "rb.plugins.setup({ spec = { { 'mine', keys = false } } })",
    );
    let loaded = load_with(std::slice::from_ref(&plugin), &off, None);
    assert!(loaded.problems.is_empty(), "{:?}", loaded.problems);
    assert!(
        !loaded
            .host
            .registries
            .keymaps
            .lock()
            .unwrap()
            .slots()
            .iter()
            .any(|s| s.key.sequence.notation() == "<F7>"),
        "keys = false leaves the manifest key unbound"
    );

    let own = scratch();
    write(
        &own,
        "init.lua",
        "rb.plugins.setup({ spec = { { 'mine', keys = {\n\
         { '<F8>', 'mine.toggle', desc = 'mine, my key' },\n\
         { '<F9>', '/help', mode = 'normal' },\n\
         } } } })",
    );
    let loaded = load_with(std::slice::from_ref(&plugin), &own, None);
    assert!(loaded.problems.is_empty(), "{:?}", loaded.problems);
    let keymaps = loaded.host.registries.keymaps.lock().unwrap();
    let slots = keymaps.slots();
    assert!(
        !slots.iter().any(|s| s.key.sequence.notation() == "<F7>"),
        "a list replaces the manifest keys"
    );
    let f8 = slots
        .iter()
        .find(|s| s.key.sequence.notation() == "<F8>")
        .expect("<F8>");
    assert_eq!(f8.key.mode, "insert", "the mode defaults to insert");
    assert_eq!(
        f8.winner,
        crate::claims::ClaimOwner::User,
        "at the layer's rank"
    );
    assert_eq!(f8.action.as_deref(), Some("mine.toggle"));
    let f9 = slots
        .iter()
        .find(|s| s.key.sequence.notation() == "<F9>")
        .expect("<F9>");
    assert_eq!(f9.key.mode, "normal");
    assert_eq!(f9.action.as_deref(), Some("/help"));
}

#[test]
fn a_spec_key_with_a_function_binds_that_function() {
    let dir = scratch();
    let plugin = keyed_plugin(&dir, Vec::new());
    let config = scratch();
    write(
        &config,
        "init.lua",
        "rb.plugins.setup({ spec = { { 'mine', keys = {\n\
         { '<F8>', function() fired = (fired or 0) + 1 end, desc = 'fire' },\n\
         } } } })",
    );
    let loaded = load_with(&[plugin], &config, None);
    assert!(loaded.problems.is_empty(), "{:?}", loaded.problems);
    let slot = slot_of(&loaded.host, "insert", "<F8>");
    assert_eq!(slot.winner, crate::claims::ClaimOwner::User);
    let action = slot.action.expect("bound");
    loaded
        .host
        .call_command(&action, serde_json::json!({}))
        .expect("the function runs");
    assert_eq!(global::<i64>(&loaded.host, "fired"), 1);
}

#[test]
fn a_plugin_script_sees_the_keys_the_users_init_bound() {
    let dir = scratch();
    let plugin = keyed_plugin(&dir, Vec::new());
    let config = scratch();
    write(
        &config,
        "init.lua",
        "rb.ui.keymap.set('insert', '<F5>', 'mine.toggle')",
    );
    let loaded = load_with(&[plugin], &config, None);
    assert!(
        global::<bool>(&loaded.host, "seen_user_key"),
        "init.lua ran before the plugin's script"
    );
}

#[test]
fn a_spec_config_function_replaces_the_default_setup_and_may_call_it() {
    let dir = scratch();
    write(
        &dir,
        "plugin.json",
        r#"{"config":{"n":{"type":"integer"}}}"#,
    );
    write(
        &dir,
        "ui/a.lua",
        "rb.plugin.setup(function(o) setup_n = o.n end)",
    );
    let plugins = [session_plugin(&dir, "mine", serde_json::json!({ "n": 1 }))];
    let config = scratch();
    write(
        &config,
        "init.lua",
        "rb.plugins.setup({ spec = { { 'mine', opts = { n = 3 },\n\
         config = function(plugin, opts)\n\
           assert(rb.vm.kind == 'ui')\n\
           config_saw = opts.n\n\
           plugin.setup({ n = opts.n + 1 })\n\
         end } } })",
    );
    let loaded = load_plan(&plugins, &config);
    assert!(loaded.problems.is_empty(), "{:?}", loaded.problems);
    assert_eq!(global::<i64>(&loaded.host, "config_saw"), 3);
    assert_eq!(global::<i64>(&loaded.host, "setup_n"), 4);

    // A config that never calls plugin.setup leaves the plugin's setup unrun.
    write(
        &config,
        "init.lua",
        "rb.plugins.setup({ spec = { { 'mine', config = function() end } } })",
    );
    let loaded = load_plan(&plugins, &config);
    assert!(matches!(
        global::<mlua::Value>(&loaded.host, "setup_n"),
        mlua::Value::Nil
    ));
}

#[test]
fn live_option_fields_record_a_patch_and_reach_the_ui() {
    let config = scratch();
    write(
        &config,
        "init.lua",
        "assert(rb.opt.ui.spinner.interval_ms == 100)\n\
         rb.opt.ui.spinner = { interval_ms = 200 }\n\
         rb.opt.ui.mouse.enabled = false\n\
         assert(rb.opt.ui.spinner.interval_ms == 200)",
    );
    let loaded = load_plan(&bundled(), &config);
    assert!(loaded.problems.is_empty(), "{:?}", loaded.problems);
    assert_eq!(
        loaded
            .host
            .registries
            .options
            .lock()
            .unwrap()
            .spinner
            .interval(),
        std::time::Duration::from_millis(200)
    );
    assert!(!mouse_enabled(&loaded.host));
    write(&config, "init.lua", "rb.opt.ui.timing.spinner_ms = 5");
    let loaded = load_plan(&bundled(), &config);
    assert!(
        loaded
            .problems
            .iter()
            .any(|p| p.error && p.message.contains("rb.opt.ui.spinner.interval_ms")),
        "the removed field names its replacement: {:?}",
        loaded.problems
    );
}

#[test]
fn a_spec_that_disagrees_with_the_daemons_set_is_a_diagnostic_and_the_daemon_wins() {
    let dir = scratch();
    write(
        &dir,
        "plugin.json",
        r#"{"config":{"n":{"type":"integer"}}}"#,
    );
    write(&dir, "ui/a.lua", "seen_n = rb.plugin.opts().n");
    let mut plugin = session_plugin(&dir, "mine", serde_json::json!({ "n": 1 }));
    // The daemon's options are the plugin's own: n = 1 was reported.
    plugin.info.opts = serde_json::json!({ "n": 1 });
    let config = scratch();
    // This VM works out n = 9 and enabled = false from a spec the daemon did
    // not see the same way.
    write(
        &config,
        "init.lua",
        "rb.plugins.setup({ spec = { { 'mine', opts = { n = 9 }, enabled = false } } })",
    );
    let build = UiBuild {
        infos: vec![plugin.info.clone()],
        project: None,
        authority: SetAuthority::Daemon,
    };
    let loaded = load(&UiLoadPlan {
        plugins: std::slice::from_ref(&plugin),
        config_dir: &config,
        build: &build,
    })
    .unwrap();
    assert_eq!(
        global::<i64>(&loaded.host, "seen_n"),
        1,
        "the daemon's options"
    );
    assert_eq!(
        loaded.plugins.len(),
        1,
        "the daemon loaded it, so the UI does"
    );
    let messages: Vec<&str> = loaded.problems.iter().map(|p| p.message.as_str()).collect();
    assert!(
        messages.iter().any(|m| m.contains("turns plugin mine off")),
        "{messages:?}"
    );
    assert!(
        messages
            .iter()
            .any(|m| m.contains("options of plugin mine differ")),
        "{messages:?}"
    );
}

#[test]
fn calls_that_name_a_plugins_registration_wait_for_the_plugins() {
    let config = scratch();
    write(
        &config,
        "init.lua",
        "order = order or {}\n\
         rb.ui.theme.set_theme('nord')\n\
         rb.ui.statusline.patch('default', { right = { 'one' } })\n\
         rb.ui.mouse.disable()",
    );
    let loaded = load_plan(&bundled(), &config);
    assert!(loaded.problems.is_empty(), "{:?}", loaded.problems);
    assert_eq!(active_theme(&loaded.host).as_deref(), Some("nord"));
    assert!(!mouse_enabled(&loaded.host));
    // After the load the same call runs at once.
    loaded
        .host
        .lua
        .load("rb.ui.theme.set_theme('one-light')")
        .exec()
        .unwrap();
    assert_eq!(active_theme(&loaded.host).as_deref(), Some("one-light"));

    // A call that fails on the replay is the file's problem, named.
    write(
        &config,
        "init.lua",
        "rb.ui.theme.set_theme('no-such-theme')",
    );
    let loaded = load_plan(&bundled(), &config);
    let problem = loaded
        .problems
        .iter()
        .find(|p| p.error && p.message.contains("rb.ui.theme.set_theme"))
        .unwrap_or_else(|| panic!("{:?}", loaded.problems));
    assert!(
        problem
            .file
            .as_deref()
            .is_some_and(|f| f.ends_with("init.lua")),
        "{problem:?}"
    );
}

// Performance: the files of a build run once. A module two files require is
// read once, and a plugin's `init` and `config` run once.
#[test]
fn the_files_of_a_build_are_evaluated_once() {
    let config = scratch();
    write(
        &config,
        "lua/shared.lua",
        "evals = (evals or 0) + 1\nreturn {}",
    );
    write(
        &config,
        "init.lua",
        "init_evals = (init_evals or 0) + 1\nrequire('shared')\nrequire('shared')",
    );
    let files = project(&[(
        ".rustbucket/init.lua",
        "project_evals = (project_evals or 0) + 1\nrequire('shared')",
    )]);
    let loaded = load_with(&bundled(), &config, Some(files));
    assert!(loaded.problems.is_empty(), "{:?}", loaded.problems);
    assert_eq!(global::<i64>(&loaded.host, "init_evals"), 1);
    assert_eq!(global::<i64>(&loaded.host, "project_evals"), 1);
    assert_eq!(global::<i64>(&loaded.host, "evals"), 1);
}

// An untrusted project runs nothing, `.rustbucket/init.local.lua` included: git on an
// untrusted tree can run code, and the tree can fake "untracked". The daemon
// sends none of it, and the UI refuses any that arrives.
#[test]
fn an_untrusted_project_runs_nothing_not_even_the_local_file() {
    let config = scratch();
    let mut files = project(&[
        (".rustbucket/init.lua", "shared_ran = true"),
        (
            ".rustbucket/init.local.lua",
            "local_ran = true\nlocal helper = require('helper')",
        ),
        (".rustbucket/after/init.lua", "after_ran = true"),
        (".rustbucket/lua/helper.lua", "return 'stray'"),
    ]);
    files.trusted = false;
    let loaded = load_with(&bundled(), &config, Some(files));
    assert!(
        loaded.problems.iter().all(|p| !p.error),
        "nothing ran, so nothing failed: {:?}",
        loaded.problems
    );
    for name in ["shared_ran", "local_ran", "after_ran"] {
        assert!(
            matches!(global::<mlua::Value>(&loaded.host, name), mlua::Value::Nil),
            "{name} ran"
        );
    }
    // With trust, all of it does.
    let files = project(&[
        (".rustbucket/init.lua", "shared_ran = true"),
        (".rustbucket/init.local.lua", "local_ran = true"),
    ]);
    let loaded = load_with(&bundled(), &config, Some(files));
    assert!(global::<bool>(&loaded.host, "shared_ran"));
    assert!(global::<bool>(&loaded.host, "local_ran"));
}

// The local file of a trusted project ranks above the shared one.
#[test]
fn a_trusted_projects_local_file_runs_as_the_local_layer() {
    let config = scratch();
    let files = project(&[
        (
            ".rustbucket/init.lua",
            "rb.ui.keymap.set('insert', '<F6>', 'quit')",
        ),
        (
            ".rustbucket/init.local.lua",
            "rb.ui.keymap.set('insert', '<F6>', 'noop')",
        ),
    ]);
    let loaded = load_with(&bundled(), &config, Some(files));
    assert_eq!(
        slot_of(&loaded.host, "insert", "<F6>").winner,
        crate::claims::ClaimOwner::ProjectLocal
    );
}

// `clear` and `disable` in a file that runs before the plugins remove what
// ranks below the file and what was claimed before the call. What the file
// registers after the call stays, whichever order the plugins load in.
#[test]
fn a_deferred_clear_or_disable_keeps_what_the_caller_registers_after_it() {
    let config = scratch();
    write(
        &config,
        "init.lua",
        r#"
        rb.ui.layout.clear()
        rb.ui.layout.register('mine', { root = { direction = 'vertical', children = {
          { panel = 'only', grow = 1 },
        } } })
        rb.ui.layout.activate('mine')
        rb.ui.panel.clear()
        rb.ui.panel.register('only', { render = function() return 'only' end })
        rb.ui.command.disable('layout')
        rb.ui.command.disable('theme')
        rb.ui.command.register('theme', { description = 'mine', run = function() end })
        "#,
    );
    let loaded = load_plan(&bundled(), &config);
    let regs = &loaded.host.registries;
    let layouts = regs.layouts.lock().unwrap();
    assert!(
        layouts.get("mine").is_some(),
        "the layout registered after clear stays"
    );
    assert!(
        layouts.get("default").is_none(),
        "the bundled layouts are gone"
    );
    assert_eq!(layouts.active(), "mine");
    drop(layouts);
    let panels = regs.panels.lock().unwrap();
    assert!(panels.contains("only"));
    assert!(!panels.contains("transcript"), "a bundled panel is cleared");
    drop(panels);
    let commands = regs.commands.lock().unwrap();
    assert!(!commands.get("layout").unwrap().enabled, "disabled");
    let theme = commands.get("theme").unwrap();
    assert!(
        theme.enabled && theme.description == "mine",
        "registered after the disable"
    );
}

// A project plugin's UI half runs the bytes the daemon hashed. They are read
// once, checked, and kept in memory, so a change on disk afterwards does not
// reach the VM.
#[test]
fn a_project_plugins_ui_half_runs_only_the_bytes_the_daemon_hashed() {
    use sha2::{Digest, Sha256};
    let dir = scratch();
    write(&dir, "ui/a.lua", "project_plugin_ran = 'hashed'");
    let hash = |text: &str| -> String {
        let mut h = Sha256::new();
        h.update(b"ui/a.lua");
        h.update([0]);
        h.update(text.as_bytes());
        h.update([0]);
        h.finalize().iter().map(|b| format!("{b:02x}")).collect()
    };
    let infos = |tree_hash: Option<String>| -> Vec<rb_schema::plugin::PluginInfo> {
        serde_json::from_value(serde_json::json!([{
            "name": "proj", "version": "1.0.0",
            "origin": { "kind": "project", "dir": dir.to_string_lossy() },
            "root": dir.to_string_lossy(), "enabled": true,
            "halves": { "ui": true }, "tree_hash": tree_hash,
        }]))
        .unwrap()
    };
    let src = sources(&scratch());
    let (plugins, problems) = src.resolve(&infos(Some(hash("project_plugin_ran = 'hashed'"))));
    assert!(problems.is_empty(), "{problems:?}");
    assert_eq!(plugins.len(), 1);
    // Edited after the check: the VM still runs what was hashed.
    write(&dir, "ui/a.lua", "project_plugin_ran = 'edited'");
    let loaded = load_plan(&plugins, &scratch());
    assert_eq!(
        global::<String>(&loaded.host, "project_plugin_ran"),
        "hashed"
    );

    // The files no longer match the hash: the plugin is refused.
    let (plugins, problems) = src.resolve(&infos(Some(hash("project_plugin_ran = 'hashed'"))));
    assert!(plugins.is_empty());
    let found = problems.iter().find(|p| p.error).expect("refused");
    assert_eq!(found.plugin.as_deref(), Some("proj"));
    assert!(found.message.contains("changed since"), "{found:?}");
    // No hash to check against is refused too.
    let (plugins, problems) = src.resolve(&infos(None));
    assert!(plugins.is_empty() && problems.iter().any(|p| p.error));
}

#[test]
fn the_after_files_run_once_every_plugin_has_loaded() {
    let dir = scratch();
    write(&dir, "ui/a.lua", "order[#order + 1] = 'plugin'");
    write(&dir, "after/ui/a.lua", "order[#order + 1] = 'plugin-after'");
    let other = scratch();
    write(&other, "ui/a.lua", "order[#order + 1] = 'other'");
    write(
        &other,
        "after/ui/a.lua",
        "order[#order + 1] = 'other-after'",
    );
    let plugins = [
        session_plugin(&dir, "mine", serde_json::json!({})),
        session_plugin(&other, "other", serde_json::json!({})),
    ];
    let config = scratch();
    write(&config, "init.lua", "order = { 'user' }");
    write(
        &config,
        "after/init.lua",
        "order[#order + 1] = 'user-after'\nrb.ui.mouse.disable()",
    );
    let files = project(&[
        (".rustbucket/init.lua", "order[#order + 1] = 'project'"),
        (
            ".rustbucket/after/init.lua",
            "order[#order + 1] = 'project-after'",
        ),
    ]);
    let loaded = load_with(&plugins, &config, Some(files));
    assert!(loaded.problems.is_empty(), "{:?}", loaded.problems);
    let order: Vec<String> = loaded
        .host
        .lua
        .load("return order")
        .eval::<mlua::Table>()
        .unwrap()
        .sequence_values::<String>()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        order,
        [
            "user",
            "project",
            "plugin",
            "other",
            "plugin-after",
            "other-after",
            "user-after",
            "project-after"
        ]
    );
    assert!(
        !mouse_enabled(&loaded.host),
        "an after file's deferred call ran"
    );
}

#[test]
fn a_daemons_options_without_base_options_are_no_mismatch_and_stay() {
    let dir = scratch();
    write(
        &dir,
        "plugin.json",
        r#"{"config":{"n":{"type":"integer","default":1}}}"#,
    );
    write(&dir, "ui/a.lua", "seen_n = rb.plugin.opts().n");
    let mut plugin = session_plugin(&dir, "mine", serde_json::json!({}));
    // A daemon that sends no base options (an older one) reports n = 5.
    plugin.info.opts = serde_json::json!({ "n": 5 });
    let build = UiBuild {
        infos: vec![plugin.info.clone()],
        project: None,
        authority: SetAuthority::Daemon,
    };
    let loaded = load(&UiLoadPlan {
        plugins: std::slice::from_ref(&plugin),
        config_dir: &scratch(),
        build: &build,
    })
    .unwrap();
    assert_eq!(global::<i64>(&loaded.host, "seen_n"), 5);
    assert!(
        !loaded.problems.iter().any(|p| p.message.contains("differ")),
        "{:?}",
        loaded.problems
    );
}

#[test]
fn rb_opt_patches_apply_as_the_file_that_wrote_them() {
    let config = scratch();
    write(
        &config,
        "init.lua",
        "rb.ui.keymap.set('insert', '<F6>', 'show_help')",
    );
    let files = project(&[(
        ".rustbucket/init.lua",
        "rb.opt.ui.keymaps = { bindings = { { mode = 'insert', key = '<F6>', action = 'quit' } } }",
    )]);
    let loaded = load_with(&bundled(), &config, Some(files));
    let slot = slot_of(&loaded.host, "insert", "<F6>");
    assert_eq!(slot.winner, crate::claims::ClaimOwner::Project);
    assert_eq!(slot.action.as_deref(), Some("quit"));
}

#[test]
fn a_plugin_with_a_ui_half_this_vm_does_not_run_binds_no_keys() {
    let mut info: rb_schema::plugin::PluginInfo = serde_json::from_value(serde_json::json!({
        "name": "ghost", "version": "1.0.0",
        "origin": { "kind": "project", "dir": "/no/such/.rustbucket" },
        "root": "/no/such/.rustbucket/plugins/ghost", "enabled": true,
        "halves": { "ui": true },
    }))
    .unwrap();
    info.keys = vec![manifest_key("<F7>")];
    let build = UiBuild {
        infos: vec![info],
        project: None,
        authority: SetAuthority::Daemon,
    };
    let loaded = load(&UiLoadPlan {
        plugins: &[],
        config_dir: &scratch(),
        build: &build,
    })
    .unwrap();
    assert!(
        !loaded
            .host
            .registries
            .keymaps
            .lock()
            .unwrap()
            .slots()
            .iter()
            .any(|s| s.key.sequence.notation() == "<F7>")
    );
}

#[test]
fn plugin_opts_in_config_are_the_final_options() {
    let dir = scratch();
    write(
        &dir,
        "plugin.json",
        r#"{"config":{"n":{"type":"integer","default":1}}}"#,
    );
    write(&dir, "ui/a.lua", "");
    let plugins = [session_plugin(&dir, "mine", serde_json::json!({ "n": 1 }))];
    let config = scratch();
    write(
        &config,
        "init.lua",
        "rb.plugins.setup({ spec = { { 'mine', opts = function(plugin, opts)\n\
           opts.n = opts.n + 6\n\
         end, init = function(plugin) init_saw = plugin.opts.n end,\n\
         config = function(plugin, opts) config_saw = plugin.opts.n end } } })",
    );
    let loaded = load_plan(&plugins, &config);
    assert!(loaded.problems.is_empty(), "{:?}", loaded.problems);
    assert_eq!(global::<i64>(&loaded.host, "config_saw"), 7);
    assert_eq!(global::<i64>(&loaded.host, "init_saw"), 7);
}

#[test]
fn a_plugins_module_can_be_changed_from_init_lua_in_the_ui_vm() {
    let config = scratch();
    write(
        &config,
        "init.lua",
        "if rb.vm.kind == 'ui' then\n\
           require('rb.ui.welcome').keys = { { 'x', 'mine' } }\n\
         end",
    );
    let loaded = load_plan(&bundled(), &config);
    assert!(loaded.problems.is_empty(), "{:?}", loaded.problems);
    let first: String = loaded
        .host
        .lua
        .load("return require('rb.ui.welcome').keys[1][2]")
        .eval()
        .unwrap();
    assert_eq!(first, "mine");
}

// A spec's `init` and `config` run as the layer of the file that wrote them,
// even when another layer named the plugin first.
#[test]
fn a_spec_function_runs_as_the_layer_that_wrote_it() {
    let dir = scratch();
    write(&dir, "ui/a.lua", "");
    let plugins = [session_plugin(&dir, "mine", serde_json::json!({}))];
    let config = scratch();
    write(
        &config,
        "init.lua",
        "rb.plugins.setup({ spec = { { 'mine',\n\
         init = function() rb.ui.keymap.set('insert', '<F5>', 'quit') end } } })",
    );
    let files = project(&[(
        ".rustbucket/init.lua",
        "rb.plugins.setup({ spec = { { 'mine',\n\
         config = function() rb.ui.keymap.set('insert', '<F6>', 'quit') end } } })",
    )]);
    let loaded = load_with(&plugins, &config, Some(files));
    assert!(
        loaded.problems.iter().all(|p| !p.error),
        "{:?}",
        loaded.problems
    );
    assert_eq!(
        slot_of(&loaded.host, "insert", "<F5>").winner,
        crate::claims::ClaimOwner::User
    );
    assert_eq!(
        slot_of(&loaded.host, "insert", "<F6>").winner,
        crate::claims::ClaimOwner::Project
    );
}

#[test]
fn a_spec_opts_function_runs_once_over_the_daemons_pre_spec_options() {
    let dir = scratch();
    write(
        &dir,
        "plugin.json",
        r#"{"config":{"tags":{"type":"list","default":[]}}}"#,
    );
    write(&dir, "ui/a.lua", "seen = #rb.plugin.opts().tags");
    let mut plugin = session_plugin(&dir, "mine", serde_json::json!({}));
    // The daemon ran the same spec: its final options hold 'work' once, and
    // `base_opts` is what they were before the spec.
    plugin.info.base_opts = serde_json::json!({ "tags": [] });
    plugin.info.opts = serde_json::json!({ "tags": ["work"] });
    let config = scratch();
    write(
        &config,
        "init.lua",
        "rb.plugins.setup({ spec = { { 'mine', opts = function(plugin, opts)\n\
           opts.tags[#opts.tags + 1] = 'work'\n\
         end } } })",
    );
    let build = UiBuild {
        infos: vec![plugin.info.clone()],
        project: None,
        authority: SetAuthority::Daemon,
    };
    let loaded = load(&UiLoadPlan {
        plugins: std::slice::from_ref(&plugin),
        config_dir: &config,
        build: &build,
    })
    .unwrap();
    assert!(
        loaded
            .problems
            .iter()
            .all(|p| !p.message.contains("differ")),
        "{:?}",
        loaded.problems
    );
    assert_eq!(global::<i64>(&loaded.host, "seen"), 1, "one 'work'");
}

#[test]
fn a_function_option_is_not_an_options_difference_and_stays_in_the_ui_vm() {
    let dir = scratch();
    // No schema: the options are the table as given.
    write(&dir, "plugin.json", "{}");
    write(
        &dir,
        "ui/a.lua",
        "seen = rb.plugin.opts().templates.substitutions.up('a')\n\
         folder = rb.plugin.opts().templates.folder",
    );
    let mut plugin = session_plugin(&dir, "mine", serde_json::json!({}));
    // The daemon ran the same spec. Its functions stay with it: the data it
    // reports has none, and `fn_opts` says where they are.
    plugin.info.base_opts = serde_json::json!({});
    plugin.info.opts = serde_json::json!({ "templates": { "folder": "t", "substitutions": {} } });
    plugin.info.fn_opts = vec!["templates.substitutions.up".to_string()];
    let config = scratch();
    write(
        &config,
        "init.lua",
        "rb.plugins.setup({ spec = { { 'mine', opts = { templates = { folder = 't',\n\
           substitutions = { up = function(s) return s:upper() end } } } } } })",
    );
    let build = UiBuild {
        infos: vec![plugin.info.clone()],
        project: None,
        authority: SetAuthority::Daemon,
    };
    let loaded = load(&UiLoadPlan {
        plugins: std::slice::from_ref(&plugin),
        config_dir: &config,
        build: &build,
    })
    .unwrap();
    assert!(
        loaded
            .problems
            .iter()
            .all(|p| !p.message.contains("differ")),
        "{:?}",
        loaded.problems
    );
    assert_eq!(global::<String>(&loaded.host, "seen"), "A");
    assert_eq!(global::<String>(&loaded.host, "folder"), "t");
    // What the UI reports back has no function.
    let reported = &loaded.plugins[0].info;
    assert!(
        !reported.opts.to_string().contains("rb_fn"),
        "{}",
        reported.opts
    );
    assert_eq!(reported.fn_opts, ["templates.substitutions.up"]);

    // A difference in data is still reported, and the daemon's data stands
    // with this VM's function.
    plugin.info.opts =
        serde_json::json!({ "templates": { "folder": "other", "substitutions": {} } });
    let build = UiBuild {
        infos: vec![plugin.info.clone()],
        project: None,
        authority: SetAuthority::Daemon,
    };
    let loaded = load(&UiLoadPlan {
        plugins: std::slice::from_ref(&plugin),
        config_dir: &config,
        build: &build,
    })
    .unwrap();
    assert!(
        loaded.problems.iter().any(|p| p.message.contains("differ")),
        "{:?}",
        loaded.problems
    );
    assert_eq!(global::<String>(&loaded.host, "folder"), "other");
    assert_eq!(global::<String>(&loaded.host, "seen"), "A");
}

#[test]
fn a_replace_after_a_clear_in_the_after_file_survives_the_clear() {
    let config = scratch();
    write(
        &config,
        "init.lua",
        "rb.ui.panel.register('mine', { render = function() return 'a' end })\n\
         rb.ui.panel.clear()",
    );
    write(
        &config,
        "after/init.lua",
        "rb.ui.panel.replace('mine', { label = 'B', render = function() return 'b' end })",
    );
    let loaded = load_plan(&bundled(), &config);
    let panels = loaded.host.registries.panels.lock().unwrap();
    assert_eq!(panels.get("mine").expect("B survives").label, "B");
}

#[test]
fn a_module_required_from_the_local_file_ranks_as_the_local_layer() {
    let config = scratch();
    let files = project(&[
        (
            ".rustbucket/init.lua",
            "rb.ui.keymap.set('insert', '<F6>', 'quit')",
        ),
        (".rustbucket/init.local.lua", "require('opts')"),
        (
            ".rustbucket/lua/opts.lua",
            "rb.ui.keymap.set('insert', '<F6>', 'noop')\n\
             rb.opt.ui.keymaps = { bindings = { { mode = 'insert', key = '<F7>', action = 'quit' } } }\n\
             rb.opt.ui.keymaps = { bindings = { { mode = 'insert', key = '<F7>', action = 'noop' } } }",
        ),
    ]);
    let loaded = load_with(&bundled(), &config, Some(files));
    assert!(
        loaded.problems.iter().all(|p| !p.error),
        "{:?}",
        loaded.problems
    );
    assert_eq!(
        slot_of(&loaded.host, "insert", "<F6>").winner,
        crate::claims::ClaimOwner::ProjectLocal
    );
    assert_eq!(
        slot_of(&loaded.host, "insert", "<F7>").winner,
        crate::claims::ClaimOwner::ProjectLocal,
        "rb.opt written by a module of the local file ranks as the local file"
    );
}

#[test]
fn the_init_files_deferred_calls_run_before_the_after_ui_files() {
    let dir = scratch();
    write(&dir, "ui/a.lua", "");
    write(&dir, "after/ui/a.lua", "seen_mouse = rb.ui.mouse.enabled()");
    let plugins = [session_plugin(&dir, "mine", serde_json::json!({}))];
    let config = scratch();
    write(&config, "init.lua", "rb.ui.mouse.disable()");
    let loaded = load_plan(&plugins, &config);
    assert!(
        !global::<bool>(&loaded.host, "seen_mouse"),
        "the deferred call had run when the plugin's after file did"
    );
}

#[test]
fn an_after_file_that_cannot_be_read_is_an_error() {
    let config = scratch();
    // A directory where the file should be.
    std::fs::create_dir_all(config.join("after/init.lua")).unwrap();
    let loaded = load_plan(&bundled(), &config);
    assert!(
        loaded.problems.iter().any(|p| p.error
            && p.file
                .as_deref()
                .is_some_and(|f| f.ends_with("after/init.lua"))),
        "{:?}",
        loaded.problems
    );
}

// A spec's `enabled` and `cond` functions run as the layer of the fragment
// that wrote them.
#[test]
fn an_enabled_function_runs_as_the_layer_that_wrote_it() {
    let dir = scratch();
    write(&dir, "ui/a.lua", "");
    let plugins = [session_plugin(&dir, "mine", serde_json::json!({}))];
    let config = scratch();
    write(
        &config,
        "init.lua",
        "rb.plugins.setup({ spec = { 'mine' } })",
    );
    let files = project(&[(
        ".rustbucket/init.lua",
        "rb.plugins.setup({ spec = { { 'mine', enabled = function()\n\
           rb.ui.keymap.set('insert', '<F6>', 'quit')\n\
           return true\n\
         end } } })",
    )]);
    let loaded = load_with(&plugins, &config, Some(files));
    assert!(
        loaded.problems.iter().all(|p| !p.error),
        "{:?}",
        loaded.problems
    );
    assert_eq!(
        slot_of(&loaded.host, "insert", "<F6>").winner,
        crate::claims::ClaimOwner::Project
    );
}

// An error in any spec function marks that plugin failed: its files do not
// run. The other plugins load.
#[test]
fn an_error_in_a_spec_function_fails_that_plugin_and_no_other() {
    for function in [
        "init = function() error('spec boom') end",
        "enabled = function() error('spec boom') end",
        "cond = function() error('spec boom') end",
        "opts = function() error('spec boom') end",
        "config = function() error('spec boom') end",
    ] {
        let bad = scratch();
        write(&bad, "ui/a.lua", "bad_ran = true");
        let good = scratch();
        write(&good, "ui/a.lua", "good_ran = true");
        let plugins = [
            session_plugin(&bad, "bad", serde_json::json!({})),
            session_plugin(&good, "good", serde_json::json!({})),
        ];
        let config = scratch();
        write(
            &config,
            "init.lua",
            &format!("rb.plugins.setup({{ spec = {{ 'good', {{ 'bad', {function} }} }} }})"),
        );
        let loaded = load_plan(&plugins, &config);
        assert!(global::<bool>(&loaded.host, "good_ran"), "{function}");
        assert!(
            loaded
                .host
                .lua
                .globals()
                .get::<Option<bool>>("bad_ran")
                .unwrap()
                .is_none()
                || function.starts_with("config"),
            "{function}: the failed plugin's files ran"
        );
        assert!(
            loaded
                .problems
                .iter()
                .any(|p| p.error && p.message.contains("spec boom")),
            "{function}: {:?}",
            loaded.problems
        );
    }
}

// --- renderers under claims ------------------------------------------------

const MINE: &str = "{ render = function(block, ctx) \
    return { kind = 'text', text = 'mine', style = 'body' } end }";

fn error_problems(loaded: &UiLoaded) -> Vec<&UiLoadProblem> {
    loaded.problems.iter().filter(|p| p.error).collect()
}

#[test]
fn a_renderer_the_user_replaced_is_not_a_duplicate_for_the_ui_component() {
    let config = scratch();
    write(
        &config,
        "init.lua",
        &format!("rb.ui.renderer.replace('content.text', {MINE})"),
    );
    let loaded = load_plan(&bundled(), &config);
    assert!(error_problems(&loaded).is_empty(), "{:?}", loaded.problems);
    let regs = &loaded.host.registries;
    assert!(
        regs.panels.lock().unwrap().contains("transcript"),
        "ui loaded fully"
    );
    assert_eq!(
        regs.claims
            .lock()
            .unwrap()
            .holder("renderer", "content.text"),
        Some(&crate::claims::ClaimOwner::User)
    );
    let mut active = String::new();
    for spec in regs.renderers.lock().unwrap().renderers() {
        if spec.id == "content.text" {
            active = format!("{spec:?}");
        }
    }
    assert!(!active.is_empty(), "a renderer is registered");
    let shown: String = loaded
        .host
        .lua
        .load(
            "local out = rb.ui.renderer.render('text', { text = 'theirs' }, {})\n\
             return type(out) == 'table' and tostring(out.text) or tostring(out)",
        )
        .eval()
        .unwrap();
    assert_eq!(shown, "mine", "the user's renderer is the active one");
}

#[test]
fn a_renderer_disable_then_replace_in_init_keeps_the_replacement() {
    let config = scratch();
    write(
        &config,
        "init.lua",
        &format!(
            "rb.ui.renderer.disable('content.text')\n\
             rb.ui.renderer.replace('content.text', {MINE})"
        ),
    );
    let loaded = load_plan(&bundled(), &config);
    assert!(error_problems(&loaded).is_empty(), "{:?}", loaded.problems);
    let renderers = loaded.host.registries.renderers.lock().unwrap();
    assert!(renderers.get("content.text").is_some());
    assert!(
        !renderers.is_disabled("content.text"),
        "the replacement registered after the disable stays on"
    );
}

#[test]
fn a_renderer_disable_in_init_switches_off_the_bundled_one() {
    let config = scratch();
    write(
        &config,
        "init.lua",
        "rb.ui.renderer.disable('content.text')",
    );
    let loaded = load_plan(&bundled(), &config);
    assert!(error_problems(&loaded).is_empty(), "{:?}", loaded.problems);
    assert!(
        loaded
            .host
            .registries
            .renderers
            .lock()
            .unwrap()
            .is_disabled("content.text")
    );
}

// --- spec functions run in their own fragment's layer ------------------------

#[test]
fn a_user_enabled_function_registers_as_the_user_when_the_project_names_the_plugin() {
    let dir = scratch();
    write(&dir, "ui/a.lua", "");
    let plugins = [session_plugin(&dir, "mine", serde_json::json!({}))];
    let config = scratch();
    write(
        &config,
        "init.lua",
        "rb.plugins.setup({ spec = { { 'mine', enabled = function()\n\
           rb.ui.action.register('from_user', function() end)\n\
           return true\n\
         end } } })",
    );
    let files = project(&[(
        ".rustbucket/init.lua",
        "rb.plugins.setup({ spec = { 'mine' } })",
    )]);
    let loaded = load_with(&plugins, &config, Some(files));
    // The project's window is the top layer's; the user's function needs the
    // user's, or its registration is refused.
    assert!(error_problems(&loaded).is_empty(), "{:?}", loaded.problems);
    assert_eq!(
        loaded
            .host
            .registries
            .claims
            .lock()
            .unwrap()
            .holder("action", "from_user"),
        Some(&crate::claims::ClaimOwner::User)
    );
}

#[test]
fn a_shared_project_opts_function_ranks_as_project_when_the_local_file_names_the_plugin() {
    let dir = scratch();
    write(&dir, "ui/a.lua", "");
    let plugins = [session_plugin(&dir, "mine", serde_json::json!({}))];
    let config = scratch();
    let files = project(&[
        (
            ".rustbucket/init.lua",
            "rb.plugins.setup({ spec = { { 'mine', opts = function(plugin, opts)\n\
               rb.ui.keymap.set('insert', '<F6>', 'quit')\n\
             end } } })",
        ),
        (
            ".rustbucket/init.local.lua",
            "rb.plugins.setup({ spec = { 'mine' } })",
        ),
    ]);
    let loaded = load_with(&plugins, &config, Some(files));
    assert!(error_problems(&loaded).is_empty(), "{:?}", loaded.problems);
    assert_eq!(
        slot_of(&loaded.host, "insert", "<F6>").winner,
        crate::claims::ClaimOwner::Project
    );
}

#[test]
fn an_init_file_may_name_a_palette_word_before_any_theme_exists_and_a_bad_word_is_a_diagnostic() {
    let config = scratch();
    write(
        &config,
        "init.lua",
        r##"
        rb.ui.hl.set("ui.border", { fg = "accent" })
        rb.ui.hl.set("x.y", { fg = "notacolor" })
        reached = true
        "##,
    );
    let loaded = load_plan(&bundled(), &config);
    assert!(global::<bool>(&loaded.host, "reached"));
    let named: Vec<_> = loaded
        .problems
        .iter()
        .filter(|p| p.message.contains("notacolor"))
        .collect();
    assert_eq!(named.len(), 1, "{:?}", loaded.problems);
    assert!(named[0].message.contains("x.y"), "{}", named[0].message);
    assert!(
        !loaded
            .problems
            .iter()
            .any(|p| p.message.contains("'accent'")),
        "{:?}",
        loaded.problems
    );
    // The group stays set, and once the load is done a bad word raises.
    let themes = loaded.host.registries.themes.lock().unwrap();
    assert!(themes.hl_names().contains(&"x.y".to_string()));
    drop(themes);
    let error = loaded
        .host
        .lua
        .load(r#"rb.ui.hl.set("x.z", { fg = "notacolor" })"#)
        .exec()
        .unwrap_err()
        .to_string();
    assert!(error.contains("notacolor"), "{error}");
}

#[test]
fn a_child_theme_that_overrides_a_palette_key_takes_the_entries_that_name_it() {
    let host = UiLuaHost::new().unwrap();
    host.lua
        .load(
            r##"
            rb.ui.theme.register("parent", {
              palette = { bg = "#000000", fg = "#ffffff", purple = "#800080", accent = "purple" },
            })
            rb.ui.theme.register("kid", { extends = "parent", palette = { purple = "#ff00ff" } })
            rb.ui.theme.replace("kid", { extends = "parent", palette = { purple = "#00ff00" } })
            "##,
        )
        .exec()
        .unwrap();
    let themes = host.registries.themes.lock().unwrap();
    assert_eq!(
        themes.get("parent").unwrap().palette["accent"],
        crate::theme::UiColor::Hex("#800080".into())
    );
    assert_eq!(
        themes.get("kid").unwrap().palette["accent"],
        crate::theme::UiColor::Hex("#00ff00".into())
    );
}

/// Only the owner's code writes the user's settings: a trusted project's
/// UI Lua cannot send `SetSettings` (it could set auto's reviewer, which a
/// project may not), and the user's own file can.
#[test]
fn a_project_cannot_write_the_users_settings_and_the_user_can() {
    const SEND: &str = "local ok, err = pcall(rb.ui.ipc.send, 'SetSettings', { session_id = 's', \
         changes = { { path = 'permissions.modes.auto.reviewer.model', value = 'm' } }, \
         paths = { 'themes.default' } })";
    let config = scratch();
    write(
        &config,
        "init.lua",
        &format!("{SEND}\nuser_sent, user_err = ok, err"),
    );
    let files = project(&[(
        ".rustbucket/init.lua",
        &format!("{SEND}\nproject_sent, project_err = ok, err"),
    )]);
    let loaded = load_with(&bundled(), &config, Some(files));
    let globals = loaded.host.lua.globals();
    assert!(
        globals.get::<bool>("user_sent").unwrap(),
        "{:?}",
        globals.get::<Option<String>>("user_err").unwrap()
    );
    assert!(!globals.get::<bool>("project_sent").unwrap());
    let error: String = globals.get("project_err").unwrap();
    assert!(error.contains("writes the user's settings"), "{error}");
}
