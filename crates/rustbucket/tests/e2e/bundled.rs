//! The runtime and the bundled plugins through the real binary: the daemon
//! embeds them, a session runs on what the runtime registers, and an
//! owner's `init.lua` still patches it.

use crate::harness::{Env, Holder, Script};
use serde_json::{Value, json};

/// The runtime that loads with no config, in load order.
const RUNTIME: [&str; 19] = [
    "export",
    "format",
    "permissions",
    "agents",
    "prompt",
    "providers",
    "rustbucket",
    "themes",
    "kit",
    "msg",
    "ui",
    "goal",
    "health",
    "update-ui",
    "usage-status",
    "util",
    "reminders",
    "teams-ui",
    "todo",
];

fn names(plugins: &Value) -> Vec<String> {
    plugins
        .as_array()
        .expect("a plugin list")
        .iter()
        .map(|p| p["name"].as_str().unwrap().to_string())
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_binary_runs_a_session_on_its_embedded_plugins_with_no_lua_on_disk() {
    // The installation has an `init.lua` for the fake provider and nothing
    // else: no `plugins/` directory, no Lua beside the binary. Everything a
    // session registers comes out of the bundle.
    let env = Env::new(Script::new()).await;
    assert!(!env.config_dir.join("plugins").exists());
    let _daemon = env.serve().await;
    let (mut holder, id) = Holder::open(&env, None).await;

    // The set a client builds its UI from: the runtime first, in load
    // order, then what is off. selfdev is opt-in, and git and dictation are
    // plugins no spec names.
    let plugins = holder.welcome["plugins"].clone();
    assert_eq!(names(&plugins)[..RUNTIME.len()], RUNTIME, "load order");
    for plugin in plugins.as_array().unwrap() {
        let name = plugin["name"].as_str().unwrap();
        let runtime = RUNTIME.contains(&name) || name == "selfdev";
        let (kind, root) = if runtime {
            ("runtime", format!("runtime:{name}"))
        } else {
            ("bundled", format!("bundled:{name}"))
        };
        assert_eq!(plugin["origin"], json!({ "kind": kind }), "{name}");
        assert_eq!(plugin["root"], root, "{name}");
        assert_eq!(plugin["enabled"], RUNTIME.contains(&name), "{name}");
        assert!(
            plugin["diagnostics"]
                .as_array()
                .unwrap()
                .iter()
                .all(|d| d["severity"] != "error"),
            "{plugin}"
        );
    }
    assert_eq!(
        names(&plugins)[RUNTIME.len()..],
        [
            "dictation",
            "git",
            "notify",
            "selfdev",
            "suggestions",
            "vim"
        ]
    );

    holder
        .send(json!({"ListPermissionModes": {"session_id": id}}))
        .await;
    let modes = holder.until("PermissionModeList").await;
    let modes: Vec<&str> = modes["modes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["name"].as_str().unwrap())
        .collect();
    for mode in ["plan", "regular", "auto"] {
        assert!(modes.contains(&mode), "{modes:?}");
    }
    // A session nobody unlocked has no launch-only mode.
    assert!(!modes.contains(&"dangerous"), "{modes:?}");

    holder.send(json!({"ListAgents": {"session_id": id}})).await;
    let agents = holder.until("AgentList").await;
    let agents: Vec<&str> = agents["agents"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["name"].as_str().unwrap())
        .collect();
    for agent in ["explore", "planner", "executor", "reviewer", "verifier"] {
        assert!(agents.contains(&agent), "{agents:?}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rb_opt_turns_a_component_off_and_what_needs_it_goes_with_it() {
    let env = Env::new(Script::new()).await;
    env.append_user_init("rb.opt.ui.enabled = false\nrb.opt.agents.enabled = false");
    let _daemon = env.serve().await;
    let (mut holder, id) = Holder::open(&env, None).await;

    let plugins = holder.welcome["plugins"].clone();
    let by_name = |name: &str| {
        plugins
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["name"] == name)
            .unwrap_or_else(|| panic!("{name}"))
            .clone()
    };
    assert_eq!(by_name("ui")["enabled"], false);
    // The goal and todo tools work with a replacement UI.
    assert_eq!(by_name("goal")["enabled"], true);
    assert_eq!(by_name("todo")["enabled"], true);
    for dependent in ["teams-ui", "usage-status"] {
        let plugin = by_name(dependent);
        assert_eq!(plugin["enabled"], false, "{dependent}");
        assert!(
            plugin["disabled_reason"].as_str().unwrap().contains("ui"),
            "{plugin}"
        );
    }
    // The enabled ones come first, so a client takes the order from the list.
    assert_eq!(
        names(&plugins)[..5],
        ["export", "format", "goal", "permissions", "prompt"],
        "{}",
        names(&plugins).join(",")
    );

    holder.send(json!({"ListAgents": {"session_id": id}})).await;
    let agents = holder.until("AgentList").await;
    assert_eq!(agents["agents"], json!([]), "the agents plugin is off");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_owner_style_init_lua_that_patches_a_mode_still_works() {
    let env = Env::new(
        Script::new()
            .tool("call_1", "shell", json!({"command": "touch ran.marker"}))
            .text("done"),
    )
    .await;
    // The owner's file, in the shape of the real one: read a stdlib mode,
    // add a rule of its own, require a bundled module by its old name.
    env.append_init_lua(
        r#"
        local ro = require("rb.permissions.read_only_shell")
        assert(ro.entries["command.ro-ls"])
        local allow = rb.permissions.get_mode("dangerous")
        allow:deny({
          id = "deny-touch",
          reason = "the owner's rule says no touching",
          when = { command = { program = "touch" } },
        })
        "#,
    );

    let out = env.rb(&["run", "--dangerous", "make the marker"]).await;

    assert_eq!(out.code, Some(0), "stderr: {}", out.stderr);
    assert!(
        !env.work_dir.join("ran.marker").exists(),
        "the owner's rule in the dangerous mode denied the call"
    );
    let requests = env.server.requests();
    let told = requests[1]["messages"]
        .as_array()
        .and_then(|messages| messages.iter().find(|m| m["role"] == "tool"))
        .and_then(|m| m["content"].as_str())
        .unwrap_or_default()
        .to_string();
    assert!(told.contains("the owner's rule says no touching"), "{told}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_user_plugin_of_a_component_name_replaces_it_whole() {
    let env = Env::new(Script::new()).await;
    // A `permissions` plugin of the user's with one mode and nothing else:
    // the session has no `plan`, but it has the mode the plugin registers.
    let plugin = env.config_dir.join("plugins/permissions");
    std::fs::create_dir_all(plugin.join("plugin")).unwrap();
    std::fs::write(
        plugin.join("plugin.json"),
        json!({ "name": "permissions", "default_enabled": true }).to_string(),
    )
    .unwrap();
    std::fs::write(
        plugin.join("plugin/modes.lua"),
        r#"rb.permissions.register_mode("regular", { label = "Mine", default = "ask", rules = {} })"#,
    )
    .unwrap();
    let _daemon = env.serve().await;
    let (mut holder, id) = Holder::open(&env, None).await;

    holder
        .send(json!({"ListPermissionModes": {"session_id": id}}))
        .await;
    let modes = holder.until("PermissionModeList").await;
    let modes: Vec<&str> = modes["modes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["name"].as_str().unwrap())
        .collect();
    assert_eq!(modes, ["regular"], "the bundled modes are gone");
    let welcome = holder.welcome["plugins"].clone();
    let mine = welcome
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == "permissions")
        .unwrap();
    assert_eq!(mine["origin"], json!({ "kind": "user" }));
    assert_eq!(mine["shadowed"], json!(["runtime:permissions"]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plugin_settings_enable_suggestions_apply_a_model_and_disable_again() {
    let env = Env::new(
        Script::new()
            .text("One test failed.")
            .text("Which test failed?"),
    )
    .await;
    let init = env.config_dir.join("init.lua");
    let original = std::fs::read(&init).unwrap();
    let _daemon = env.serve().await;
    let (mut holder, id) = Holder::open(&env, None).await;
    let select = |settings: &Value| {
        let catalog = settings["fields"][0]["value"].as_array().unwrap();
        for plugin in catalog {
            assert_ne!(plugin["origin"]["kind"], "runtime", "{plugin}");
        }
        catalog
            .iter()
            .find(|p| p["name"] == "suggestions")
            .unwrap()
            .clone()
    };
    holder
        .send(json!({"GetSettings": {"session_id":id,"paths":["plugins"]}}))
        .await;
    let catalog = holder.until("Settings").await;
    assert_eq!(select(&catalog)["enabled"], false);
    assert_eq!(select(&catalog)["options"][0]["key"], "model");
    let set = |changes: Value| json!({"SetSettings":{"session_id":id,"paths":["plugins"],"changes":changes}});
    holder
        .send(set(
            json!([{"path":"plugins.suggestions.enabled","value":true},
        {"path":"plugins.suggestions.opts.model","value":"fake/fake-1"}]),
        ))
        .await;
    let changed = holder.until("Settings").await;
    let plugin = select(&changed);
    assert_eq!(plugin["enabled"], true, "{plugin} {}", changed["error"]);
    assert_eq!(plugin["options"][0]["value"], "fake/fake-1");
    holder
        .send(json!({"SendMessage":{"session_id":id,"content":"check tests"}}))
        .await;
    let answer = holder.until("AssistantMessageFinished").await;
    holder.until("TurnReady").await;
    assert_eq!(env.server.requests().len(), 1);
    let ask = json!({"PluginRequest":{"session_id":id,"plugin":"suggestions","method":"next",
        "id":12,"params":{"id":answer["message"]["id"]}}});
    holder.send(ask.clone()).await;
    let reply = holder.until("PluginReply").await;
    assert_eq!(reply["result"]["text"], "Which test failed?", "{reply}");
    holder.send(ask).await;
    holder.until("PluginReply").await;
    assert_eq!(env.server.requests().len(), 2);
    holder
        .send(set(
            json!([{"path":"plugins.suggestions.opts.model","value":123}]),
        ))
        .await;
    let refused = holder.until("Settings").await;
    assert!(refused["error"].is_string());
    holder
        .send(set(
            json!([{"path":"plugins.suggestions.enabled","value":false}]),
        ))
        .await;
    let changed = holder.until("Settings").await;
    assert_eq!(select(&changed)["enabled"], false);
    assert_eq!(std::fs::read(init).unwrap(), original);
}
