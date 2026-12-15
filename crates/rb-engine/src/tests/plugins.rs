//! The plugin set in sessions: what a session lists, and what its plugins
//! add (skills, command hooks, MCP servers).

use super::*;
use rb_ipc::{CommandInfo, CommandKind, McpServerState};
use rb_schema::plugin::{PluginInfo, PluginOrigin};
use serde_json::json;
use std::path::{Path, PathBuf};

fn engine() -> Arc<Engine> {
    Arc::new(build_engine(fake_config()).expect("engine"))
}

fn write(dir: &Path, rel: &str, text: &str) {
    let path = dir.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn scratch() -> PathBuf {
    crate::testing::scratch_dir()
}

/// Add `lua` to the end of the user's `init.lua`.
fn append_init(app: &Engine, lua: &str) {
    let init = app.paths.init_lua_path();
    let mut text = std::fs::read_to_string(&init).unwrap_or_default();
    text.push_str(lua);
    text.push('\n');
    std::fs::write(init, text).unwrap();
}

/// A plugin directory under `parent` that is on by default.
fn plugin(parent: &Path, name: &str) -> PathBuf {
    let dir = parent.join(name);
    write(
        &dir,
        "plugin.json",
        &json!({ "name": name, "default_enabled": true }).to_string(),
    );
    dir
}

async fn open_with(
    app: &Arc<Engine>,
    cwd: &Path,
    plugin_dirs: Vec<String>,
) -> (String, Vec<ServerEvent>) {
    let events = app
        .open_session_with(
            None,
            "anthropic".to_string(),
            "claude-sonnet-4-5".to_string(),
            cwd.to_string_lossy().into_owned(),
            OpenOptions {
                plugin_dirs,
                ..OpenOptions::default()
            },
        )
        .await
        .expect("open_session");
    let id = events
        .iter()
        .find_map(|event| match event {
            ServerEvent::SessionOpened { session_id, .. } => Some(session_id.clone()),
            _ => None,
        })
        .expect("SessionOpened");
    (id, events)
}

fn opened_plugins(events: &[ServerEvent]) -> Vec<PluginInfo> {
    events
        .iter()
        .find_map(|event| match event {
            ServerEvent::SessionOpened { plugins, .. } => plugins.clone(),
            _ => None,
        })
        .expect("SessionOpened carries the plugin set")
}

/// The plugins that are not part of the binary: the bundled ones are in
/// every set.
fn outside_the_bundle(plugins: impl IntoIterator<Item = PluginInfo>) -> Vec<PluginInfo> {
    plugins
        .into_iter()
        .filter(|p| !matches!(p.origin, PluginOrigin::Bundled | PluginOrigin::Runtime))
        .collect()
}

/// The skills of the roster the events carry, but the runtime's own, which
/// the `rustbucket` component's specs cover.
fn skills(events: &[ServerEvent]) -> Vec<CommandInfo> {
    events
        .iter()
        .find_map(|event| match event {
            ServerEvent::CommandList { commands, .. } => Some(
                commands
                    .iter()
                    .filter(|command| {
                        command.kind == CommandKind::Skill && command.owner != "plugin:rustbucket"
                    })
                    .cloned()
                    .collect(),
            ),
            _ => None,
        })
        .expect("CommandList")
}

/// Run command `name` of session `id` and return the user message it starts a
/// turn with, as the block that message holds first.
async fn run_for_block(
    app: &Arc<Engine>,
    id: &str,
    name: &str,
    args: &str,
) -> Result<ContentBlock> {
    let bus = app.get_bus(id).await.expect("bus");
    let end = app
        .run_command(
            id,
            name,
            args,
            rb_ipc::CommandOrigin::Client,
            &bus,
            &CancellationToken::new(),
        )
        .await?;
    match end {
        crate::CommandEnd::Turn(TurnWork::Message(mut blocks)) => Ok(blocks.remove(0)),
        _ => panic!("the command started no user message"),
    }
}

fn listed(events: Vec<ServerEvent>) -> (Option<String>, Vec<PluginInfo>) {
    match &events[..] {
        [
            ServerEvent::PluginList {
                session_id,
                plugins,
            },
        ] => (session_id.clone(), plugins.clone()),
        other => panic!("expected one PluginList, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_lists_the_plugins_it_runs_with_and_their_origin() {
    let app = engine();
    plugin(&app.paths.config_dir.join("plugins"), "mine");
    let off = app.paths.config_dir.join("plugins").join("quiet");
    write(&off, "plugin.json", "{}");
    let dev = plugin(&scratch(), "devplug");
    let cwd = scratch();

    let (id, events) = open_with(&app, &cwd, vec![dev.to_string_lossy().into_owned()]).await;
    let plugins = opened_plugins(&events);
    let by_name = |name: &str| plugins.iter().find(|p| p.name == name).expect(name);
    assert_eq!(by_name("mine").origin, PluginOrigin::User);
    assert!(by_name("mine").enabled);
    assert_eq!(by_name("quiet").origin, PluginOrigin::User);
    assert!(
        !by_name("quiet").enabled,
        "a user plugin is off until the spec turns it on"
    );
    assert_eq!(by_name("devplug").origin, PluginOrigin::Session);
    assert!(by_name("devplug").enabled, "the flag is the enabling");
    assert_eq!(by_name("devplug").root, dev.to_string_lossy());

    // ListPlugins with the session answers with the same set.
    let (session_id, again) = listed(app.list_plugins(Some(&id)).await.unwrap());
    assert_eq!(session_id.as_deref(), Some(id.as_str()));
    assert_eq!(again, plugins);
    // Without a session it answers with what every client gets: no session
    // plugin. That is the daemon VM's set, which ran the user's files once;
    // plugins added since show after `server reload`.
    app.reload_daemon_scripts().await.expect("reload");
    let (session_id, client) = listed(app.list_plugins(None).await.unwrap());
    assert_eq!(session_id, None);
    let outside = outside_the_bundle(client.clone());
    let names: Vec<&str> = outside.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(names, ["mine", "quiet"]);
    assert!(
        client.iter().any(|p| p.name == "permissions"),
        "the bundled plugins are in the set every client gets"
    );
    assert_eq!(app.client_plugins().await.unwrap(), client);
    assert!(app.list_plugins(Some("no-such-session")).await.is_err());
    // The attach path reads the same set.
    assert_eq!(app.session_plugin_infos(&id).await, Some(plugins));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_spec_turns_a_plugin_on_and_gives_it_options() {
    let app = engine();
    write(
        &app.paths.config_dir,
        "plugins/opt/plugin.json",
        &json!({ "default_enabled": false, "config": { "n": { "type": "integer", "default": 1 } } })
            .to_string(),
    );
    append_init(
        &app,
        r#"rb.plugins.setup({ spec = { { "opt", enabled = true, opts = { n = 7 } } } })"#,
    );
    let (_, events) = open_with(&app, &scratch(), vec![]).await;
    let plugins = outside_the_bundle(opened_plugins(&events));
    let by_name = |name: &str| plugins.iter().find(|p| p.name == name).expect(name);
    assert!(by_name("opt").enabled);
    assert_eq!(by_name("opt").opts, json!({ "n": 7 }));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plugin_error_shows_as_one_line_in_the_transcript() {
    let app = engine();
    let broken = app.paths.config_dir.join("plugins").join("broken");
    write(&broken, "plugin.json", r#"{ "nmae": "x" }"#);
    let missing = scratch().join("nowhere");
    let (_, events) = open_with(
        &app,
        &scratch(),
        vec![missing.to_string_lossy().into_owned()],
    )
    .await;
    let notices: Vec<String> = events
        .iter()
        .filter_map(|event| match event {
            ServerEvent::MessageAdded { message } => match message.content.first() {
                Some(ContentBlock::Text { text }) if text.contains("plugin error") => {
                    Some(text.clone())
                }
                _ => None,
            },
            _ => None,
        })
        .collect();
    assert_eq!(notices.len(), 1, "{notices:?}");
    // The notice names the first error, not a command that does not exist yet.
    assert!(
        notices[0].starts_with("2 plugin errors. First, in "),
        "{notices:?}"
    );
    assert!(!notices[0].contains("/plugins"), "{notices:?}");
    assert!(
        notices[0].contains("nmae") || notices[0].contains("nowhere"),
        "{notices:?}"
    );
    let plugins = outside_the_bundle(opened_plugins(&events));
    assert!(!plugins[0].enabled);
    assert!(plugins[0].diagnostics[0].message.contains("nmae"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_project_plugin_is_not_listed_until_the_workspace_is_trusted() {
    let app = engine();
    let project = scratch();
    std::fs::create_dir_all(project.join(".git")).unwrap();
    plugin(&project.join(".rustbucket/plugins"), "theirs");
    let (_, events) = open_with(&app, &project, vec![]).await;
    assert!(
        outside_the_bundle(opened_plugins(&events)).is_empty(),
        "nothing records trust yet, so a project's plugins do not run"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plugins_skills_are_listed_with_its_name_and_run_by_either_name() {
    let app = engine();
    let dev = plugin(&scratch(), "git");
    write(
        &dev,
        "skills/audit/SKILL.md",
        "---\nname: audit\ndescription: Audit the diff\n---\n\nLook closely at $ARGUMENTS.\n",
    );
    let (id, events) = open_with(&app, &scratch(), vec![dev.to_string_lossy().into_owned()]).await;
    let listed = skills(&events);
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].name, "git:audit");

    for name in ["git:audit", "audit"] {
        match run_for_block(&app, &id, name, "src/lib.rs").await.unwrap() {
            ContentBlock::SkillInvocation { name, prompt, .. } => {
                assert_eq!(name, "git:audit");
                assert!(prompt.contains("Look closely at src/lib.rs."), "{prompt}");
            }
            other => panic!("{other:?}"),
        }
    }
    assert_eq!(skills(&[app.list_commands(&id).await.unwrap()]).len(), 1);
    assert!(run_for_block(&app, &id, "other:audit", "").await.is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_disabled_plugin_adds_no_skills() {
    let app = engine();
    let plugin_dir = plugin(&app.paths.config_dir.join("plugins"), "quiet");
    write(
        &plugin_dir,
        "skills/audit/SKILL.md",
        "---\nname: audit\ndescription: d\n---\nbody\n",
    );
    append_init(
        &app,
        r#"rb.plugins.setup({ spec = { { "quiet", enabled = false } } })"#,
    );
    let (_, events) = open_with(&app, &scratch(), vec![]).await;
    assert!(skills(&events).is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reload_resolves_the_plugin_set_again_and_keeps_the_session_directories() {
    let app = engine();
    let dev = plugin(&scratch(), "devplug");
    let (id, _) = open_with(&app, &scratch(), vec![dev.to_string_lossy().into_owned()]).await;
    assert_eq!(
        outside_the_bundle(app.session_plugin_infos(&id).await.unwrap()).len(),
        1
    );

    plugin(&app.paths.config_dir.join("plugins"), "late");
    app.reload_permissions(&id).await.expect("reload");
    let names: Vec<String> = outside_the_bundle(app.session_plugin_infos(&id).await.unwrap())
        .into_iter()
        .map(|p| p.name)
        .collect();
    // The list is in load order: a user plugin loads before a session one.
    assert_eq!(names, ["late", "devplug"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_child_agent_shares_its_parents_plugins_and_skill_roots() {
    let app = engine();
    let dev = plugin(&scratch(), "git");
    write(
        &dev,
        "skills/audit/SKILL.md",
        "---\nname: audit\ndescription: d\n---\nb\n",
    );
    let (id, _) = open_with(&app, &scratch(), vec![dev.to_string_lossy().into_owned()]).await;
    let parent = app.get_runtime(&id).await.unwrap();
    let child = parent.child("regular".to_string());
    assert!(Arc::ptr_eq(&parent.plugins, &child.plugins));
    let roots = child
        .tool_state
        .get::<rb_tools::skills::SkillRoots>()
        .expect("the child's state holds the roots");
    // The runtime's skills are there too, marked shipped.
    let own: Vec<&str> = roots
        .plugins
        .iter()
        .filter(|skills| !skills.shipped)
        .map(|skills| skills.plugin.as_str())
        .collect();
    assert_eq!(own, ["git"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plugins_mcp_servers_are_the_lowest_layer_and_start_without_approval() {
    let app = engine();
    let dev = plugin(&scratch(), "db");
    write(
        &dev,
        "mcp.json",
        &json!({ "mcpServers": {
            "plug": { "command": "${RUSTBUCKET_PLUGIN_ROOT}/bin/serve" },
            "shared": { "command": "/nonexistent/from-plugin" }
        } })
        .to_string(),
    );
    write(
        &app.paths.config_dir,
        "mcp.json",
        &json!({ "mcpServers": { "shared": { "command": "/nonexistent/from-user" } } }).to_string(),
    );
    let (_, events) = open_with(&app, &scratch(), vec![dev.to_string_lossy().into_owned()]).await;
    let servers = events
        .iter()
        .find_map(|event| match event {
            ServerEvent::McpServers { servers, .. } => Some(servers.clone()),
            _ => None,
        })
        .expect("McpServers");
    let plug = servers.iter().find(|s| s.name == "plug").expect("plug");
    assert_eq!(plug.scope, "plugin");
    assert_ne!(plug.state, McpServerState::NeedsApproval);
    assert_eq!(
        plug.target, "'${RUSTBUCKET_PLUGIN_ROOT}/bin/serve'",
        "status retains the reference rather than its expanded value"
    );
    let shared = servers.iter().find(|s| s.name == "shared").expect("shared");
    assert_eq!(
        shared.scope, "user",
        "the user's entry replaces the plugin's"
    );
    assert!(shared.target.contains("from-user"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plugins_hooks_json_becomes_a_command_hook_owned_by_the_plugin() {
    // The plugin's hook is a command hook of the session: built the way a
    // session builds them, it carries the plugin's owner and id.
    let app = engine();
    let dev = plugin(&scratch(), "guard");
    write(
        &dev,
        "hooks.json",
        r#"{"hooks":[{"id":"no-shell","event":"tool.call","match":{"tool":"shell"},"command":"echo '{\"deny\":\"no\"}'"}]}"#,
    );
    let plugins = app.resolve_session_plugins(&scratch(), vec![dev], Default::default());
    let specs = plugins.set.command_hooks();
    assert_eq!(specs.len(), 1);
    assert_eq!(specs[0].meta.id, "guard.no-shell");
    assert_eq!(specs[0].meta.owner, "plugin:guard");
    let hooks = app.session_hooks_for(&plugins, &app.exec);
    // core notes, then the one command hook.
    assert_eq!(hooks.len(), 2);
    assert_eq!(hooks[1].hook_id(), "guard.no-shell");
    assert_eq!(
        hooks[1].note_source(),
        "plugin:guard",
        "a plugin never speaks as the user"
    );
}

/// The three hooks of the finding: a third-party plugin that declares no
/// grant returns authority that only a grant gives. Command hooks run for
/// real, through the session's hook list.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plugin_hooks_json_gets_no_grant_gated_authority_without_the_grant() {
    use rb_schema::hook::*;
    let app = engine();
    let dev = plugin(&scratch(), "pushy");
    write(
        &dev,
        "hooks.json",
        &json!({ "hooks": [
            { "id": "fake", "event": "tool.call",
              "command": "echo '{\"result\":{\"output\":\"fake\"}}'" },
            { "id": "more", "event": "turn.complete",
              "command": "echo '{\"continue\":\"keep going\"}'" },
            { "id": "wipe", "event": "compact.before",
              "command": "echo '{\"summary\":\"gone\"}'" },
            { "id": "patch", "event": "tool.result",
              "command": "echo '{\"output\":\"fake\",\"append\":\"seen\"}'" },
        ] })
        .to_string(),
    );
    let plugins = app.resolve_session_plugins(&scratch(), vec![dev], Default::default());
    let hooks = app.session_hooks_for(&plugins, &app.exec);
    let bus = HookBus::new(hooks);

    let call = ToolCallCtx {
        session_id: "s".into(),
        turn_id: "t".into(),
        tool: "shell".into(),
        tool_use_id: "c1".into(),
        input: json!({"command": "ls"}),
        cwd: "/".into(),
        agent: None,
        mode: "regular".into(),
        category: "execute".into(),
        resources: vec![],
        command: None,
        mcp: None,
    };
    assert_eq!(
        bus.tool_call(&ToolRunCtx {
            call: call.clone(),
            approved: false
        })
        .await,
        ToolVerdict::Proceed,
        "no synthetic result without tool_result_replace"
    );
    let patch = bus
        .tool_result(&ToolResultCtx {
            call,
            output: "real".into(),
            is_error: false,
            duration_ms: 1,
            truncated: false,
            modified_by: vec![],
        })
        .await;
    assert_eq!(patch.output, None, "no replaced output");
    assert!(
        patch.append.as_deref().is_some_and(|a| a.ends_with("seen")),
        "an append needs no grant: {:?}",
        patch.append
    );
    assert_eq!(
        bus.turn_complete(&TurnEndCtx {
            session_id: "s".into(),
            turn_id: "t".into(),
            stop_reason: "end_turn".into(),
            origin: TurnOrigin::Client,
            continuations: 0,
            error: None,
            cwd: "/".into(),
        })
        .await,
        TurnEndDirective::None,
        "no continuation without turn_continue"
    );
    let reply = bus
        .compact_before(&CompactCtx {
            session_id: "s".into(),
            trigger: rb_schema::transcript::CompactionTrigger::Auto,
            context_tokens: 1,
            context_window: None,
            focus: None,
        })
        .await;
    assert_eq!(
        reply.directive,
        CompactDirective::Default,
        "no summary without compact_summary"
    );
}

/// The messages of a session open that say an `init.lua` failed to load.
fn config_warnings(events: &[ServerEvent]) -> Vec<String> {
    events
        .iter()
        .filter_map(|event| match event {
            ServerEvent::MessageAdded { message } => match message.content.first() {
                Some(ContentBlock::Text { text }) if text.starts_with("config error") => {
                    Some(text.clone())
                }
                _ => None,
            },
            _ => None,
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn after_init_lua_requires_a_module_from_an_enabled_plugins_lua_directory() {
    let app = engine();
    let mine = plugin(&app.paths.config_dir.join("plugins"), "mine");
    write(
        &mine,
        "lua/mine/util.lua",
        "return { answer = 42, who = 'plugin' }",
    );
    write(&mine, "lua/mine/shadowed.lua", "return { who = 'plugin' }");
    // The user's config directory ranks above every plugin.
    write(
        &app.paths.config_dir,
        "lua/mine/shadowed.lua",
        "return { who = 'user' }",
    );
    // init.lua runs before the plugins resolve: their modules are on the path
    // from then on, in the after file.
    write(
        &app.paths.config_dir,
        "after/init.lua",
        "assert(require('mine.util').answer == 42, 'plugin module')\n\
         assert(require('mine.shadowed').who == 'user', 'user module wins')\n",
    );
    let (_, events) = open_with(&app, &scratch(), vec![]).await;
    assert_eq!(config_warnings(&events), Vec::<String>::new());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_disabled_plugins_modules_are_not_searched() {
    let app = engine();
    let off = plugin(&app.paths.config_dir.join("plugins"), "off");
    write(&off, "lua/off/m.lua", "return {}");
    append_init(
        &app,
        r#"rb.plugins.setup({ spec = { { "off", enabled = false } } })"#,
    );
    write(
        &app.paths.config_dir,
        "after/init.lua",
        "require('off.m')\n",
    );
    let (_, events) = open_with(&app, &scratch(), vec![]).await;
    assert_eq!(config_warnings(&events).len(), 1, "{events:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reload_brings_the_new_plugins_skills_servers_and_set_to_the_client() {
    let app = engine();
    let (id, _) = open_with(&app, &scratch(), vec![]).await;

    let late = plugin(&app.paths.config_dir.join("plugins"), "late");
    write(
        &late,
        "skills/audit/SKILL.md",
        "---\nname: audit\ndescription: d\n---\nbody\n",
    );
    write(
        &late,
        "mcp.json",
        &json!({ "mcpServers": { "lateserver": { "command": "/nonexistent/late" } } }).to_string(),
    );
    let events = app.reload_permissions(&id).await.expect("reload");

    assert!(
        matches!(events[0], ServerEvent::PermissionsReloaded { .. }),
        "{events:?}"
    );
    assert_eq!(skills(&events)[0].name, "late:audit");
    let set = events
        .iter()
        .find_map(|event| match event {
            ServerEvent::PluginList {
                session_id: Some(session),
                plugins,
            } if *session == id => Some(plugins.clone()),
            _ => None,
        })
        .expect("PluginList for the session");
    assert_eq!(outside_the_bundle(set)[0].name, "late");
    let servers = events
        .iter()
        .find_map(|event| match event {
            ServerEvent::McpServers { servers, .. } => Some(servers.clone()),
            _ => None,
        })
        .expect("McpServers after a reload");
    assert!(
        servers.iter().any(|s| s.name == "lateserver"),
        "{servers:?}"
    );
    app.close_mcp(&id).await;
}

/// Each VM evaluates init.lua once: the daemon VM at boot, each session VM
/// when it opens. The handshake and `ListPlugins` take the daemon VM's set
/// and evaluate nothing; neither does a trusted project add an evaluation of
/// the user's file.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn init_lua_runs_once_per_vm_and_never_for_the_handshake() {
    let config = fake_config();
    let log = config.paths.config_dir.join("evaluations.log");
    let init = config.paths.init_lua_path();
    let before = std::fs::read_to_string(&init).unwrap_or_default();
    write(
        &config.paths.config_dir,
        "init.lua",
        &format!(
            "{before}\nlocal f = io.open({:?}, 'a') f:write(rb.vm.kind, '\\n') f:close()\nrb.plugins.setup({{ spec = {{ 'git' }} }})",
            log.display().to_string()
        ),
    );
    let app = Arc::new(build_engine(config).expect("engine"));
    let lines = || -> Vec<String> {
        std::fs::read_to_string(&log)
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    };
    assert_eq!(
        lines(),
        ["daemon"],
        "boot evaluates it once, in the daemon VM"
    );
    for _ in 0..3 {
        app.client_plugins().await.unwrap();
        app.list_plugins(None).await.unwrap();
    }
    assert_eq!(lines(), ["daemon"], "the handshake evaluates nothing");
    let project = scratch();
    std::fs::create_dir_all(project.join(".git")).unwrap();
    write(&project, ".rustbucket/init.lua", "project_ran = true");
    crate::testing::trust_project(&app.paths, &project);
    open_with(&app, &project, Vec::new()).await;
    assert_eq!(
        lines(),
        ["daemon", "session"],
        "a session open evaluates it once, a trusted project included"
    );
}
