//! The plugin set through the real binary: which plugins the daemon found
//! and from where, and what a plugin adds to a session.

use crate::harness::{Env, Holder, Script};
use serde_json::{Value, json};
use std::path::Path;

fn write(dir: &Path, rel: &str, text: &str) {
    let path = dir.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).expect("create dir");
    std::fs::write(path, text).expect("write file");
}

/// A plugin directory `<parent>/<name>` with a manifest that turns it on.
fn plugin(parent: &Path, name: &str) -> std::path::PathBuf {
    let dir = parent.join(name);
    write(
        &dir,
        "plugin.json",
        &json!({ "name": name, "version": "1.0.0", "default_enabled": true }).to_string(),
    );
    dir
}

/// The plugins that are not part of the binary.
fn outside_the_bundle(plugins: &Value) -> Vec<&Value> {
    plugins
        .as_array()
        .expect("a plugin list")
        .iter()
        .filter(|p| p["origin"]["kind"] != "bundled" && p["origin"]["kind"] != "runtime")
        .collect()
}

fn named<'a>(plugins: &'a Value, name: &str) -> &'a Value {
    plugins
        .as_array()
        .expect("a plugin list")
        .iter()
        .find(|p| p["name"] == name)
        .unwrap_or_else(|| panic!("no plugin {name} in {plugins}"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_root_lists_its_plugin_with_the_session_origin() {
    let env = Env::new(Script::new()).await;
    plugin(&env.config_dir.join("plugins"), "mine");
    let dev = plugin(env.root(), "devplug");
    let _daemon = env.serve().await;

    let (mut holder, id) = Holder::open_with(
        &env,
        None,
        json!({ "plugin_dirs": [dev.to_string_lossy()] }),
    )
    .await;

    // The handshake carries what every client gets: the user's plugin, and
    // not the session's.
    let welcome = holder.welcome["plugins"].clone();
    assert_eq!(named(&welcome, "mine")["origin"], json!({ "kind": "user" }));
    assert_eq!(outside_the_bundle(&welcome).len(), 1, "{welcome}");

    // The session's plugins ride on SessionOpened (read here from ListPlugins,
    // which answers with the same set) with their origin and root.
    holder
        .send(json!({ "ListPlugins": { "session_id": id } }))
        .await;
    let list = holder.until("PluginList").await;
    assert_eq!(list["session_id"], id.as_str());
    let plugins = &list["plugins"];
    let devplug = named(plugins, "devplug");
    assert_eq!(devplug["origin"], json!({ "kind": "session" }));
    assert_eq!(devplug["enabled"], true);
    assert_eq!(devplug["root"], dev.to_string_lossy().as_ref());
    assert_eq!(devplug["version"], "1.0.0");
    assert_eq!(named(plugins, "mine")["origin"], json!({ "kind": "user" }));

    // Without a session: the client set.
    holder.send(json!({ "ListPlugins": {} })).await;
    let list = holder.until("PluginList").await;
    assert!(list.get("session_id").is_none());
    assert_eq!(outside_the_bundle(&list["plugins"]).len(), 1);

    // An observer that attaches gets the session's set with the attach.
    let mut observer = Holder::connect(&env).await;
    observer
        .send(json!({ "AttachSession": { "session_id": id } }))
        .await;
    let accepted = observer.until("AttachAccepted").await;
    named(&accepted["plugins"], "devplug");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_session_open_event_carries_the_set_and_a_broken_plugin_is_reported() {
    let env = Env::new(Script::new()).await;
    write(
        &env.config_dir,
        "plugins/broken/plugin.json",
        r#"{"nmae":"x"}"#,
    );
    let _daemon = env.serve().await;

    let (mut holder, _) = Holder::open_with(&env, None, json!({})).await;
    let events = holder.drain(std::time::Duration::from_millis(300)).await;
    let notice = events.iter().any(|(name, body)| {
        name == "MessageAdded"
            && body
                .to_string()
                .contains("1 plugin error. First, in broken:")
    });
    assert!(notice, "{events:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plugins_hooks_json_vetoes_a_shell_call_and_its_skill_is_listed() {
    let env = Env::new(
        Script::new()
            .tool("call_1", "shell", json!({"command": "touch ran.marker"}))
            .text("done"),
    )
    .await;
    let guard = plugin(&env.config_dir.join("plugins"), "guard");
    write(
        &guard,
        "hooks.json",
        r#"{"hooks":[{"id":"no-shell","event":"tool.call","match":{"tool":"shell"},
            "command":["sh","-c","cat > /dev/null; echo '{\"deny\": \"the plugin says no\"}'"]}]}"#,
    );
    write(
        &guard,
        "skills/audit/SKILL.md",
        "---\nname: audit\ndescription: Audit the diff\n---\n\nLook closely.\n",
    );

    let out = env
        .rb(&["run", "--permission-mode", "allow", "make the marker"])
        .await;

    assert_eq!(out.code, Some(0), "stderr: {}", out.stderr);
    assert!(
        !env.work_dir.join("ran.marker").exists(),
        "the plugin's hook vetoed the call, so it never ran"
    );
    let requests = env.server.requests();
    assert_eq!(requests.len(), 2, "the model was told and answered");
    let told = requests[1]["messages"]
        .as_array()
        .and_then(|messages| messages.iter().find(|m| m["role"] == "tool"))
        .and_then(|m| m["content"].as_str())
        .unwrap_or_default();
    assert_eq!(told, "the plugin says no");

    let _daemon = env.serve().await;
    let (mut holder, _) = Holder::open(&env, None).await;
    let roster = holder.until("CommandList").await;
    let skill = roster["commands"]
        .as_array()
        .and_then(|commands| commands.iter().find(|c| c["kind"] == "skill"))
        .unwrap_or_else(|| panic!("no skill in {roster}"));
    assert_eq!(skill["name"], "guard:audit", "{roster}");
    assert_eq!(skill["short"], "audit", "{roster}");
}
