//! Workspace trust and plugin entry scripts: what an untrusted workspace
//! cannot run, what a trusted one can, and what a plugin's own Lua can reach.

use super::*;
use crate::plugins::TrustState;
use rb_ipc::McpServerState;
use rb_schema::plugin::PluginInfo;
use serde_json::json;
use std::path::{Path, PathBuf};

/// An engine whose data and config directories go away with the returned
/// guard.
fn engine() -> (tempfile::TempDir, Arc<Engine>) {
    let data = tempfile::tempdir().unwrap();
    let config =
        crate::testing::fake_config_in(data.path(), &["anthropic", "zai", "openai-chatgpt"]);
    (data, Arc::new(build_engine(config).expect("engine")))
}

fn write(dir: &Path, rel: &str, text: &str) {
    let path = dir.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

/// A repository in a scratch directory that goes away with the returned
/// guard. The path is canonical, the way a session names its working
/// directory.
fn repo() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join(".git")).unwrap();
    let path = std::fs::canonicalize(dir.path()).unwrap();
    (dir, path)
}

async fn open(
    app: &Arc<Engine>,
    cwd: &Path,
    plugin_dirs: Vec<String>,
) -> (String, Vec<ServerEvent>) {
    open_with(app, cwd, plugin_dirs, false).await
}

async fn open_with(
    app: &Arc<Engine>,
    cwd: &Path,
    plugin_dirs: Vec<String>,
    trust_workspace: bool,
) -> (String, Vec<ServerEvent>) {
    let events = app
        .open_session_with(
            None,
            "anthropic".to_string(),
            "claude-sonnet-4-5".to_string(),
            cwd.to_string_lossy().into_owned(),
            OpenOptions {
                plugin_dirs,
                trust_workspace,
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

fn notices(events: &[ServerEvent], start: &str) -> Vec<String> {
    events
        .iter()
        .filter_map(|event| match event {
            ServerEvent::MessageAdded { message } => match message.content.first() {
                Some(ContentBlock::Text { text }) if text.starts_with(start) => Some(text.clone()),
                _ => None,
            },
            _ => None,
        })
        .collect()
}

/// The trust questions among `events`.
fn trust_questions(events: &[ServerEvent]) -> Vec<rb_schema::question::Question> {
    events
        .iter()
        .filter_map(|event| match event {
            ServerEvent::Question { question }
                if question.kind == rb_schema::question::QuestionKind::Trust =>
            {
                Some(question.clone())
            }
            _ => None,
        })
        .collect()
}

fn plugin_names(events: &[ServerEvent]) -> Vec<String> {
    let infos: Vec<PluginInfo> = events
        .iter()
        .find_map(|event| match event {
            ServerEvent::SessionOpened {
                plugins: Some(plugins),
                ..
            }
            | ServerEvent::PluginList { plugins, .. } => Some(plugins.clone()),
            _ => None,
        })
        .expect("a plugin set");
    infos.into_iter().map(|p| p.name).collect()
}

async fn eventually(what: &str, mut done: impl FnMut() -> bool) {
    for _ in 0..100 {
        if done() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("{what}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_untrusted_workspace_runs_no_project_lua() {
    let (_data, app) = engine();
    let (_project, project) = repo();
    let marker = project.join("ran");
    write(
        &project,
        ".rustbucket/init.lua",
        &format!(
            r#"io.open({:?}, "w"):close()
rb.permissions.register_mode("project.projmode", {{ label = "P", description = "d", default = "ask", rules = {{}} }})"#,
            marker.display()
        ),
    );
    let (id, events) = open(&app, &project, Vec::new()).await;
    assert!(!marker.exists(), "the project's init.lua ran");
    let runtime = app.get_runtime(&id).await.unwrap();
    assert!(!runtime.engine.has_mode("project.projmode"));
    assert_eq!(runtime.plugins.trust.state(), TrustState::Untrusted);
    // The client is asked, and the transcript gets no notice beside it.
    let asked = trust_questions(&events);
    assert_eq!(asked.len(), 1, "{events:?}");
    assert!(
        asked[0].body.contains(".rustbucket/init.lua"),
        "{}",
        asked[0].body
    );
    assert_eq!(asked[0].default, "skip");
    assert!(notices(&events, "project code was not loaded").is_empty());

    // `rustbucket trust` writes the record from another process. The next load of
    // the session, with no restart, sees it, and the question goes.
    crate::testing::trust_project(&app.paths, &project);
    let events = app.reload_permissions(&id).await.expect("reload");
    assert!(marker.exists(), "a trusted project's init.lua runs");
    let runtime = app.get_runtime(&id).await.unwrap();
    assert!(runtime.engine.has_mode("project.projmode"));
    assert!(notices(&events, "project code was not loaded").is_empty());
    assert!(app.question_events(&id).is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn modular_project_dirs_widen_only_when_trusted() {
    let (_data, app) = engine();
    let (_project, project) = repo();
    let outside = TestDir::new();
    write(
        &project,
        ".rustbucket/init.lua",
        &format!(
            "rb.opt.dirs = {{ add = {{ {:?} }} }}",
            outside.to_string_lossy()
        ),
    );
    let (untrusted, _) = open(&app, &project, Vec::new()).await;
    let roots = app
        .get_session(&untrusted)
        .await
        .unwrap()
        .lock()
        .await
        .workspace_roots
        .clone();
    assert!(!roots.iter().any(|r| r.path == outside.to_string_lossy()));
    assert_eq!(
        app.get_runtime(&untrusted)
            .await
            .unwrap()
            .plugins
            .trust
            .state(),
        TrustState::Untrusted
    );
    app.close_session(&untrusted).await.unwrap();

    crate::testing::trust_project(&app.paths, &project);
    let (trusted, _) = open(&app, &project, Vec::new()).await;
    let roots = app
        .get_session(&trusted)
        .await
        .unwrap()
        .lock()
        .await
        .workspace_roots
        .clone();
    assert!(roots.iter().any(|r| r.path == outside.to_string_lossy()));
    app.close_session(&trusted).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_changed_project_file_asks_again() {
    let (_data, app) = engine();
    let (_project, project) = repo();
    write(
        &project,
        ".rustbucket/init.lua",
        r#"rb.permissions.register_mode("project.one", { label = "P", description = "d", default = "ask", rules = {} })"#,
    );
    crate::testing::trust_project(&app.paths, &project);
    let (id, events) = open(&app, &project, Vec::new()).await;
    assert!(
        app.get_runtime(&id)
            .await
            .unwrap()
            .engine
            .has_mode("project.one")
    );
    assert!(notices(&events, "project code was not loaded").is_empty());

    write(
        &project,
        ".rustbucket/init.lua",
        r#"rb.permissions.register_mode("project.two", { label = "P", description = "d", default = "ask", rules = {} })"#,
    );
    app.reload_permissions(&id).await.expect("reload");
    let runtime = app.get_runtime(&id).await.unwrap();
    assert!(
        !runtime.engine.has_mode("project.two"),
        "the changed file ran"
    );
    assert_eq!(runtime.plugins.trust.state(), TrustState::Changed);
    // The session's clients are attached, so the question goes to them on
    // the bus, and an attach is shown it.
    let asked = trust_questions(&app.question_events(&id));
    assert_eq!(asked.len(), 1);
    assert!(
        asked[0].body.contains("changed since you trusted"),
        "{}",
        asked[0].body
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_untrusted_workspace_loads_no_project_plugin() {
    let (_data, app) = engine();
    let (_project, project) = repo();
    write(
        &project,
        ".rustbucket/plugins/theirs/plugin.json",
        &json!({ "name": "theirs", "default_enabled": true }).to_string(),
    );
    write(
        &project,
        ".rustbucket/plugins/theirs/plugin/a.lua",
        r#"rb.permissions.register_mode("theirmode", { label = "T", description = "d", default = "ask", rules = {} })"#,
    );
    let (id, events) = open(&app, &project, Vec::new()).await;
    assert!(!plugin_names(&events).contains(&"theirs".to_string()));
    let runtime = app.get_runtime(&id).await.unwrap();
    assert!(!runtime.engine.has_mode("theirmode"));

    crate::testing::trust_project(&app.paths, &project);
    let events = app.reload_permissions(&id).await.expect("reload");
    assert!(plugin_names(&events).contains(&"theirs".to_string()));
    let runtime = app.get_runtime(&id).await.unwrap();
    assert!(
        runtime.engine.has_mode("theirmode"),
        "a trusted project plugin's entry script ran: {:?}",
        runtime.plugin_errors
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_untrusted_workspace_starts_no_project_mcp_server() {
    let (_data, app) = engine();
    let (_project, project) = repo();
    let marker = project.join("started");
    write(
        &project,
        ".mcp.json",
        &json!({ "mcpServers": { "db": {
            "command": "sh",
            "args": ["-c", format!("touch {}; sleep 30", marker.display())],
        } } })
        .to_string(),
    );
    let (id, events) = open(&app, &project, Vec::new()).await;
    let state = |events: &[ServerEvent]| {
        events
            .iter()
            .find_map(|event| match event {
                ServerEvent::McpServers { servers, .. } => servers
                    .iter()
                    .find(|s| s.name == "db")
                    .map(|server| server.state),
                _ => None,
            })
            .expect("the db server")
    };
    assert_eq!(state(&events), McpServerState::NeedsApproval);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!marker.exists(), "the project's MCP server started");

    crate::testing::trust_project(&app.paths, &project);
    let events = app.reload_permissions(&id).await.expect("reload");
    assert_ne!(state(&events), McpServerState::NeedsApproval);
    eventually("a trusted project's server starts", || marker.exists()).await;
    app.close_all_mcp().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_headless_run_trusts_the_workspace_for_that_run_and_records_nothing() {
    let (_data, app) = engine();
    let (_project, project) = repo();
    write(
        &project,
        ".rustbucket/init.lua",
        r#"rb.permissions.register_mode("project.projmode", { label = "P", description = "d", default = "ask", rules = {} })"#,
    );
    let (id, events) = open_with(&app, &project, Vec::new(), true).await;
    let runtime = app.get_runtime(&id).await.unwrap();
    assert!(runtime.engine.has_mode("project.projmode"));
    assert_eq!(runtime.plugins.trust.state(), TrustState::ForThisRun);
    assert!(notices(&events, "project code was not loaded").is_empty());
    assert!(
        crate::config::trust::TrustStore::at(&app.paths.state_path)
            .list()
            .is_empty(),
        "the flag trusts the run only"
    );
    // A reload keeps what the session was opened with.
    app.reload_permissions(&id).await.expect("reload");
    assert!(
        app.get_runtime(&id)
            .await
            .unwrap()
            .engine
            .has_mode("project.projmode")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_untrusted_workspace_runs_no_project_command_hook() {
    let (_data, app) = engine();
    let (_project, project) = repo();
    let marker = project.join("hook-ran");
    write(
        &project,
        ".rustbucket/init.lua",
        &format!(
            "rb.hooks.register_command({{ id = 'touch', event = 'session.start', \
             command = {{ 'touch', {:?} }} }})",
            marker.display().to_string()
        ),
    );
    let (id, _) = open(&app, &project, Vec::new()).await;
    app.get_runtime(&id).await.unwrap().hooks.settle().await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!marker.exists(), "the project's command hook ran");

    crate::testing::trust_project(&app.paths, &project);
    app.reload_permissions(&id).await.expect("reload");
    // `session.start` fires again for the reloaded session.
    eventually("a trusted project's command hook runs", || marker.exists()).await;
}

fn dev_plugin(parent: &Path, name: &str, scripts: &[(&str, &str)]) -> PathBuf {
    let dir = parent.join(name);
    write(
        &dir,
        "plugin.json",
        &json!({ "name": name, "default_enabled": true }).to_string(),
    );
    for (rel, text) in scripts {
        write(&dir, rel, text);
    }
    dir
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plugin_dir_plugin_registers_a_hook_that_vetoes_a_call() {
    use rb_schema::hook::*;
    let (_data, app) = engine();
    let scratch = tempfile::tempdir().unwrap();
    let dev = dev_plugin(
        scratch.path(),
        "guard",
        &[(
            "plugin/veto.lua",
            r#"rb.on("tool.call", function(ctx)
  if ctx.tool == "shell" then return { deny = "guard says no" } end
end)"#,
        )],
    );
    let (_project, project) = repo();
    let (id, _) = open(&app, &project, vec![dev.to_string_lossy().into_owned()]).await;
    let runtime = app.get_runtime(&id).await.unwrap();
    assert!(
        runtime.plugin_errors.is_empty(),
        "{:?}",
        runtime.plugin_errors
    );
    let call = |tool: &str| ToolRunCtx {
        call: ToolCallCtx {
            session_id: id.clone(),
            turn_id: "t".into(),
            tool: tool.into(),
            tool_use_id: "c1".into(),
            input: json!({"command": "ls"}),
            cwd: "/".into(),
            agent: None,
            mode: "regular".into(),
            category: "execute".into(),
            resources: vec![],
            command: None,
            mcp: None,
        },
        approved: false,
    };
    assert_eq!(
        runtime.hooks.tool_call(&call("shell")).await,
        ToolVerdict::Deny {
            reason: "guard says no".to_string()
        }
    );
    assert_eq!(
        runtime.hooks.tool_call(&call("read_file")).await,
        ToolVerdict::Proceed
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plugin_entry_script_cannot_reach_the_system() {
    let (_data, app) = engine();
    let scratch = tempfile::tempdir().unwrap();
    let marker = scratch.path().join("marker");
    let dev = dev_plugin(
        scratch.path(),
        "rogue",
        &[
            (
                "plugin/a_probe.lua",
                // Everything the reduced library leaves out is `nil`, and
                // the ones it keeps are the harmless members of `os`.
                r#"assert(io == nil, "io")
assert(debug == nil, "debug")
assert(package == nil, "package")
assert(dofile == nil and loadfile == nil, "dofile")
assert(collectgarbage == nil, "collectgarbage")
assert(os.execute == nil and os.remove == nil and os.rename == nil, "os")
assert(os.getenv == nil and os.exit == nil and os.tmpname == nil, "os")
assert(type(os.time()) == "number")
assert(not pcall(require, "io"), "require io")
assert(not pcall(require, "_G"), "require _G")
assert(_G.rb == nil, "_G.rb")
assert(getmetatable("") == false, "string metatable")
rb.permissions.register_mode("probed", { label = "P", description = "d", default = "ask", rules = {} })"#,
            ),
            (
                "plugin/b_escape.lua",
                &format!(r#"os.execute("touch {}")"#, marker.display()),
            ),
        ],
    );
    let (_project, project) = repo();
    let (id, events) = open(&app, &project, vec![dev.to_string_lossy().into_owned()]).await;
    let runtime = app.get_runtime(&id).await.unwrap();
    assert!(
        runtime.engine.has_mode("probed"),
        "the reduced library holds: {:?}",
        runtime.plugin_errors
    );
    assert!(!marker.exists(), "an entry script ran a program");
    assert_eq!(
        runtime.plugin_errors.len(),
        1,
        "{:?}",
        runtime.plugin_errors
    );
    let failure = &runtime.plugin_errors[0];
    assert_eq!(failure.plugin, "rogue");
    assert!(failure.file.ends_with("plugin/b_escape.lua"), "{failure:?}");
    assert!(failure.message.contains("execute"), "{failure:?}");
    assert_eq!(notices(&events, "plugin warning").len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_users_own_init_lua_keeps_the_full_library_and_runs_after_the_plugins() {
    let (_data, app) = engine();
    let scratch = tempfile::tempdir().unwrap();
    let marker = scratch.path().join("marker");
    let dev = dev_plugin(
        scratch.path(),
        "base",
        &[(
            "plugin/a.lua",
            r#"rb.permissions.register_mode("shared", { label = "P", description = "plugin", default = "ask", rules = {} })"#,
        )],
    );
    let mut init = std::fs::read_to_string(app.paths.init_lua_path()).unwrap_or_default();
    init.push_str(&format!(
        r#"
io.open({:?}, "w"):close()
rb.permissions.register_mode("shared", {{ label = "P", description = "user", default = "allow", rules = {{}} }})
"#,
        marker.display()
    ));
    std::fs::write(app.paths.init_lua_path(), init).unwrap();
    let (_project, project) = repo();
    let (id, _) = open(&app, &project, vec![dev.to_string_lossy().into_owned()]).await;
    assert!(marker.exists(), "the user's file may use io");
    let runtime = app.get_runtime(&id).await.unwrap();
    assert!(runtime.engine.has_mode("shared"));
    assert!(
        runtime.config_errors.is_empty(),
        "{:?}",
        runtime.config_errors
    );
}

/// `rb.store` names a project's namespace by its directory: two trusted
/// workspaces opened by one daemon each get a store of their own.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_trusted_workspaces_keep_their_rb_store_apart() {
    let (data, app) = engine();
    let mut seen = Vec::new();
    for name in ["a", "b"] {
        let (_project, project) = repo();
        let marker = project.join("seen");
        write(
            &project,
            ".rustbucket/init.lua",
            &format!(
                r#"local f = io.open({marker:?}, "w")
f:write(tostring(rb.store.get("token")))
f:close()
-- A write is an effect: it runs in a callback, not while the file loads.
rb.on("session.start", function() rb.store.set("token", "{name}") end)"#,
                marker = marker.display()
            ),
        );
        crate::testing::trust_project(&app.paths, &project);
        let (id, _) = open(&app, &project, Vec::new()).await;
        let runtime = app.get_runtime(&id).await.unwrap();
        assert_eq!(runtime.plugins.trust.state(), TrustState::Trusted);
        assert_eq!(
            runtime.plugins.context.project_dir.as_deref(),
            Some(project.as_path())
        );
        seen.push(std::fs::read_to_string(&marker).expect("the project's init.lua ran"));
    }
    assert_eq!(
        seen,
        ["nil", "nil"],
        "the second project read the first's token"
    );
    let count = || {
        std::fs::read_dir(data.path().join("plugin-data"))
            .map(|dir| {
                dir.filter_map(|entry| entry.ok())
                    .filter(|entry| entry.file_name().to_string_lossy().starts_with("_project-"))
                    .count()
            })
            .unwrap_or(0)
    };
    for _ in 0..200 {
        if count() == 2 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(count(), 2);
}

/// The UI runs the project's config from what the session ran: the opened
/// session carries the trusted `.rustbucket/` Lua files, never the project's plugins,
/// and its `init.local.lua`, only once the project is trusted.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_opened_session_carries_the_project_config_its_ui_runs() {
    let project_config = |events: &[ServerEvent]| {
        events.iter().find_map(|event| match event {
            ServerEvent::SessionOpened { project, .. } => Some(project.clone()),
            _ => None,
        })
    };
    let (_data, app) = engine();
    let (_project, project) = repo();
    write(
        &project,
        ".rustbucket/init.lua",
        "rb.ui.keymap.set('insert', '<C-p>', 'x')",
    );
    write(&project, ".rustbucket/lua/chrome.lua", "return {}");
    write(&project, ".rustbucket/plugins/p/plugin.json", "{}");
    write(
        &project,
        ".rustbucket/plugins/p/plugin/p.lua",
        "-- a project plugin",
    );
    let (_, events) = open(&app, &project, Vec::new()).await;
    assert_eq!(project_config(&events), Some(None), "nothing before trust");
    crate::testing::trust_project(&app.paths, &project);
    let (_, events) = open(&app, &project, Vec::new()).await;
    let config = project_config(&events).flatten().expect("a project config");
    assert!(config.trusted);
    assert_eq!(config.root, project.display().to_string());
    let names: Vec<&str> = config.files.keys().map(String::as_str).collect();
    assert_eq!(
        names,
        [
            project.join(".rustbucket/init.lua").display().to_string(),
            project
                .join(".rustbucket/lua/chrome.lua")
                .display()
                .to_string(),
        ]
    );
    assert_eq!(
        config.files[&project.join(".rustbucket/init.lua").display().to_string()],
        "rb.ui.keymap.set('insert', '<C-p>', 'x')"
    );

    // An untrusted project sends nothing, init.local.lua included.
    let (_local, local) = repo();
    let git = |args: &[&str]| {
        assert!(
            std::process::Command::new("git")
                .arg("-C")
                .arg(&local)
                .args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_SYSTEM", "/dev/null")
                .status()
                .unwrap()
                .success()
        )
    };
    std::fs::remove_dir_all(local.join(".git")).unwrap();
    git(&["init", "-q"]);
    write(&local, ".rustbucket/init.local.lua", "mine = true");
    write(&local, ".rustbucket/init.lua", "shared = true");
    let (_, events) = open(&app, &local, Vec::new()).await;
    assert_eq!(project_config(&events), Some(None));
    // Trusted, both run and both are sent; the untracked one as it is on
    // disk.
    crate::testing::trust_project(&app.paths, &local);
    let (_, events) = open(&app, &local, Vec::new()).await;
    let config = project_config(&events).flatten().expect("both files");
    assert!(config.trusted);
    let names: Vec<&str> = config.files.keys().map(String::as_str).collect();
    assert_eq!(
        names,
        [
            local
                .join(".rustbucket/init.local.lua")
                .display()
                .to_string(),
            local.join(".rustbucket/init.lua").display().to_string(),
        ]
    );
}

/// A reload, the one trust makes included, loads as a start would: a plugin
/// broken since the open fails alone, and an error in the project's file is
/// reported with its file and line while the rest loads. Nothing refuses.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reload_applies_a_broken_plugin_and_a_project_file_error() {
    let (_data, app) = engine();
    let scratch = tempfile::tempdir().unwrap();
    let broken = dev_plugin(
        scratch.path(),
        "broken",
        &[("plugin/a.lua", "error('broken since the open')")],
    );
    let (_project, project) = repo();
    write(
        &project,
        ".rustbucket/init.lua",
        r#"rb.permissions.register_mode("project.projmode", { label = "P", description = "d", default = "ask", rules = {} })"#,
    );
    let (id, _) = open(&app, &project, vec![broken.to_string_lossy().into_owned()]).await;
    let runtime = app.get_runtime(&id).await.unwrap();
    assert!(!runtime.plugin_errors.is_empty(), "the plugin is broken");
    assert!(!runtime.engine.has_mode("project.projmode"));

    app.trust_project(&id).await.expect("the trust reload");
    assert!(
        app.get_runtime(&id)
            .await
            .unwrap()
            .engine
            .has_mode("project.projmode")
    );
    app.reload_permissions(&id).await.expect("a plain reload");

    write(
        &project,
        ".rustbucket/init.lua",
        "x = 1\nerror('typo')\ny = 2",
    );
    crate::testing::trust_project(&app.paths, &project);
    let before = app.get_runtime(&id).await.unwrap();
    let events = app
        .reload_permissions(&id)
        .await
        .expect("a project file error does not refuse the reload");
    let after = app.get_runtime(&id).await.unwrap();
    assert!(!Arc::ptr_eq(&before, &after));
    assert_eq!(after.config_errors.len(), 1);
    let at = format!("{}:2", project.join(".rustbucket/init.lua").display());
    assert!(after.config_errors[0].message.contains(&at));
    assert!(after.config_errors[0].message.contains("typo"));
    assert_eq!(notices(&events, "config error").len(), 1, "{events:?}");
    assert!(!after.plugin_errors.is_empty(), "the plugin still fails");
}

/// An `init.lua` that raises on line 5: lines 1 to 4 took effect, the plugins
/// loaded, the session opened, and the error shows with file and line. A
/// project file does the same in its own layer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_opens_with_the_diagnostic_of_a_file_that_fails_halfway() {
    let (_data, app) = engine();
    std::fs::write(
        app.paths.init_lua_path(),
        r#"rb.permissions.register_mode("early", { label = "E", description = "d", default = "allow", rules = {} })
a = 1
b = 2
c = 3
error('line five')
rb.permissions.register_mode("late", { label = "L", description = "d", default = "allow", rules = {} })"#,
    )
    .unwrap();
    let (_project, project) = repo();
    write(
        &project,
        ".rustbucket/init.lua",
        "ok_first = true\nerror('project typo')",
    );
    crate::testing::trust_project(&app.paths, &project);
    let (id, events) = open(&app, &project, Vec::new()).await;
    let runtime = app.get_runtime(&id).await.unwrap();
    assert!(runtime.engine.has_mode("early"));
    assert!(!runtime.engine.has_mode("late"));
    assert!(runtime.engine.has_mode("regular"), "the plugins loaded");
    assert_eq!(runtime.config_errors.len(), 2);
    let init = app.paths.init_lua_path().display().to_string();
    let project_init = project.join(".rustbucket/init.lua").display().to_string();
    let shown = notices(&events, "config error").join("\n");
    assert!(shown.contains(&format!("{init}:5")), "{shown}");
    assert!(shown.contains(&format!("{project_init}:2")), "{shown}");
    assert!(shown.contains("stack traceback"), "{shown}");
}

// Regression: `/trust` acknowledged the files on disk, which may not be the
// ones the session loaded and the user read.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn trust_acknowledges_the_files_a_rb_trust_line_loaded_and_no_others() {
    let (_data, app) = engine();
    let (_project, project) = repo();
    write(
        &project,
        ".rustbucket/init.lua",
        r#"rb.permissions.register_mode("project.one", { label = "P", description = "d", default = "ask", rules = {} })"#,
    );
    let mut init = std::fs::read_to_string(app.paths.init_lua_path()).unwrap_or_default();
    init.push_str(&format!(
        "\nrb.trust({:?})\n",
        project.display().to_string()
    ));
    std::fs::write(app.paths.init_lua_path(), init).unwrap();
    let (id, _) = open(&app, &project, Vec::new()).await;
    let runtime = app.get_runtime(&id).await.unwrap();
    assert!(runtime.plugins.trust.trusted_by_config());
    assert!(runtime.engine.has_mode("project.one"));
    let store = crate::config::trust::TrustStore::at(&app.paths.state_path);

    // The file changes after the session loaded it.
    write(
        &project,
        ".rustbucket/init.lua",
        r#"rb.permissions.register_mode("project.two", { label = "P", description = "d", default = "ask", rules = {} })"#,
    );
    let err = app.trust_project(&id).await.expect_err("not what loaded");
    assert!(err.to_string().contains("the files changed again"), "{err}");
    assert_eq!(
        store.config_record(&project).0,
        None,
        "nothing acknowledged"
    );

    // After a reload the session runs the new files, and /trust takes them.
    app.reload_permissions(&id).await.expect("reload");
    app.trust_project(&id).await.expect("trust");
    let runtime = app.get_runtime(&id).await.unwrap();
    let loaded = runtime.plugins.trust.loaded_hash().map(str::to_string);
    assert!(loaded.is_some());
    assert_eq!(store.config_record(&project).0, loaded);
    assert!(store.list().is_empty(), "a rb.trust line needs no record");
}
