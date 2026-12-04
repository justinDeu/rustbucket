//! Daemon script reloads: a spec in an after file and an unheld claim, each a
//! diagnostic the reload applies with.

use crate::script::LuaHost;
use crate::testing::{build_engine, fake_config};
use rb_ipc::ServerEvent;
use serde_json::json;
use std::path::Path;

fn write(dir: &Path, rel: &str, text: &str) {
    let path = dir.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

/// A user plugin `name`, on by default, with the given manifest keys and
/// files.
fn plugin(parent: &Path, name: &str, manifest: serde_json::Value, files: &[(&str, &str)]) {
    let mut manifest = manifest;
    manifest["default_enabled"] = json!(true);
    write(&parent.join(name), "plugin.json", &manifest.to_string());
    for (rel, text) in files {
        write(&parent.join(name), rel, text);
    }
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

#[tokio::test]
async fn a_spec_in_an_after_file_rejects_the_daemon_reload_without_swapping() {
    let mut config = fake_config();
    config.settings.models_fetch_enabled = false;
    let dir = config.paths.config_dir.clone();
    plugin(
        &dir.join("plugins"),
        "configured",
        json!({"config":{"n":{"type":"integer","default":1}}}),
        &[
            ("plugin/a.lua", "-- session half"),
            (
                "service/a.lua",
                "rb.plugin.setup(function(o) seen_n=o.n end)",
            ),
        ],
    );
    let init = std::fs::read_to_string(dir.join("init.lua")).unwrap_or_default();
    write(
        &dir,
        "init.lua",
        &format!(
            "{init}\nrb.plugins.setup({{ spec = {{ {{ 'configured', opts = {{ n = 3 }} }} }} }})"
        ),
    );
    let engine = std::sync::Arc::new(build_engine(config).unwrap());
    let old = engine.daemon_vm();
    assert_eq!(plugin_global::<i64>(old.host(), "configured", "seen_n"), 3);
    // The spec is init.lua's: an after file that declares plugins fails.
    write(
        &dir,
        "after/init.lua",
        "rb.plugins.setup({ spec = { { 'configured', opts = { n = 7 } } } })",
    );
    // The file fails at that call and the reload applies, reporting it.
    engine.reload_daemon_scripts().await.unwrap();
    assert!(!std::sync::Arc::ptr_eq(&old, &engine.daemon_vm()));
    assert!(!engine.daemon_vm().problems().is_empty());
    assert_eq!(
        plugin_global::<i64>(engine.daemon_vm().host(), "configured", "seen_n"),
        3
    );
}

#[tokio::test]
async fn an_unheld_claim_is_a_diagnostic_and_the_reload_applies() {
    let mut config = fake_config();
    config.settings.models_fetch_enabled = false;
    let dir = config.paths.config_dir.clone();
    let init = std::fs::read_to_string(dir.join("init.lua")).unwrap_or_default();
    write(
        &dir,
        "init.lua",
        &format!("{init}\nrb.opt.tools={{max_result_chars=1234}}"),
    );
    let engine = std::sync::Arc::new(build_engine(config).unwrap());
    let old = engine.daemon_vm();
    write(
        &dir,
        "init.lua",
        &format!(
            "{init}\nrb.opt.tools={{max_result_chars=5678}}\nrb.opt.claims={{['tool_replace:web_fetch']='missing'}}"
        ),
    );
    let events = engine
        .reload_daemon_scripts()
        .await
        .expect("the reload applies");
    let problems = match events.as_slice() {
        [ServerEvent::DaemonScriptsReloaded { problems, .. }] => problems.clone(),
        other => panic!("{other:?}"),
    };
    assert!(
        problems
            .iter()
            .any(|p| p.contains("init.lua:") && p.contains("does not hold that claim")),
        "{problems:?}"
    );
    assert!(!std::sync::Arc::ptr_eq(&old, &engine.daemon_vm()));
    assert_eq!(
        engine.daemon_vm().host().configured_tool_result_chars(0),
        5678,
        "the rest of the file applied"
    );
}
