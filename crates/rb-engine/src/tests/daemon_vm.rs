//! The daemon VM (plugins 7.3): one VM at boot, scratch mode for the user's
//! `init.lua`, the `service/` halves, the daemon's events and what they say
//! about the clients attached, `rb.sessions`, and `ReloadDaemonScripts`.

use super::*;
use crate::script::LuaHost;
use crate::testing::{FnProvider, TestSession, test_session, text, tool_calls};
use rb_ipc::ClientKind;
use rb_schema::session::SessionOrigin;
use serde_json::json;
use std::path::Path;

fn write(dir: &Path, rel: &str, body: &str) {
    let path = dir.join(rel);
    std::fs::create_dir_all(path.parent().expect("a parent")).expect("make the directory");
    std::fs::write(path, body).expect("write the file");
}

/// A config whose directory holds the user's `init.lua` and the plugins the
/// test gives, each as `(path under plugins/, text)`.
fn config_in(dir: &Path, init: &str, plugins: &[(&str, &str)]) -> AppConfig {
    let mut config = crate::testing::fake_config_in(dir, &[]);
    config.settings.models_fetch_enabled = false;
    write(dir, "init.lua", init);
    for (rel, body) in plugins {
        write(dir, &format!("plugins/{rel}"), body);
    }
    config
}

/// The manifest of a user plugin that is on by default.
fn manifest(name: &str) -> (String, String) {
    (
        format!("{name}/plugin.json"),
        json!({ "name": name, "default_enabled": true }).to_string(),
    )
}

/// The text of a global table of `plugin`'s environment, one entry each.
fn notes(host: &LuaHost, plugin: &str, name: &str) -> Vec<String> {
    let env = rb_lua::env::env_of(host.lua(), &rb_lua::Owner::Plugin(plugin.to_string()))
        .expect("env")
        .expect("the plugin has an environment");
    match env.table().get::<Option<mlua::Table>>(name).expect(name) {
        Some(table) => table
            .sequence_values::<String>()
            .map(|v| v.expect("a string"))
            .collect(),
        None => Vec::new(),
    }
}

/// A global of the user's own files.
fn user_notes(host: &LuaHost, name: &str) -> Vec<String> {
    match host
        .lua()
        .globals()
        .get::<Option<mlua::Table>>(name)
        .expect(name)
    {
        Some(table) => table
            .sequence_values::<String>()
            .map(|v| v.expect("a string"))
            .collect(),
        None => Vec::new(),
    }
}

/// A plugin `probe` whose service half records what the daemon tells it.
fn probe(service: &str) -> Vec<(String, String)> {
    vec![
        manifest("probe"),
        (
            "probe/service/probe.lua".to_string(),
            format!("log = {{}}\nlocal function note(text) log[#log + 1] = text end\n{service}"),
        ),
    ]
}

fn as_refs(files: &[(String, String)]) -> Vec<(&str, &str)> {
    files
        .iter()
        .map(|(rel, body)| (rel.as_str(), body.as_str()))
        .collect()
}

async fn engine_over(config: AppConfig) -> Arc<Engine> {
    let engine = Arc::new(build_engine(config).expect("build_engine"));
    engine.adopt_vm_watch();
    engine
}

async fn open(engine: &Arc<Engine>, cwd: &Path, origin: SessionOrigin) -> String {
    let events = engine
        .open_session_with(
            None,
            "anthropic".to_string(),
            "claude-sonnet-4-5".to_string(),
            cwd.to_string_lossy().into_owned(),
            OpenOptions {
                origin,
                ..OpenOptions::default()
            },
        )
        .await
        .expect("open_session_with");
    events
        .iter()
        .find_map(|event| match event {
            ServerEvent::SessionOpened { session_id, .. } => Some(session_id.clone()),
            _ => None,
        })
        .expect("a session opened")
}

async fn run_turn(engine: &Arc<Engine>, id: &str, message: &str) {
    let runner = TurnRunner::new(engine.clone());
    let cancel = runner.claim(id).await.expect("the slot is free");
    let bus = engine.get_bus(id).await.expect("bus");
    runner
        .run(
            id.to_string(),
            bus,
            cancel,
            TurnWork::Message(vec![ContentBlock::Text {
                text: message.to_string(),
            }]),
        )
        .await;
}

#[test]
fn boot_builds_one_vm() {
    let dir = TestDir::new();
    let config = config_in(&dir, "rb.providers.register(\"anthropic\")\n", &[]);
    let before = crate::script::vms_built();
    let engine = build_engine(config).expect("build_engine");
    assert_eq!(
        crate::script::vms_built() - before,
        1,
        "boot builds the daemon VM and no other"
    );
    assert!(
        engine
            .daemon_vm()
            .providers()
            .iter()
            .any(|p| p.name == "anthropic" && p.registered),
        "the providers come from that VM"
    );
}

/// The owner's files read registries as well as writing them: they take a
/// mode a plugin defined and build their own from it, in `after/init.lua`.
/// The daemon VM has no session plugin there, so the session namespaces take
/// the calls and do nothing; an error would skip the rest of the file, the
/// provider registrations with it.
#[test]
fn an_after_file_that_reads_session_registries_goes_on_in_the_daemon_vm() {
    let dir = TestDir::new();
    write(
        &dir,
        "init.lua",
        "seen = { rb.vm.kind, tostring(rb.vm.scratch) }\n",
    );
    write(
        &dir,
        "after/init.lua",
        r#"
local allow = rb.permissions.get_mode("dangerous")
local rules = allow:clone().rules
rb.permissions.register_mode("mine", { label = "Mine", description = "d", default = "ask", rules = rules })
for _, agent in ipairs(rb.agents.list()) do error("no agent in the daemon VM: " .. agent.name) end
rb.providers.register("zai-coding")
"#,
    );
    let vm = crate::script::daemon_vm::DaemonVm::build(
        &crate::config::Paths::new(dir.to_path_buf(), dir.to_path_buf()),
        &crate::testing::bundled_plugins(),
        &rb_tools::exec::Exec::local(),
    )
    .expect("the daemon VM builds");
    assert_eq!(vm.problems(), Vec::<String>::new());
    assert!(
        vm.providers()
            .iter()
            .any(|p| p.name == "zai-coding" && p.registered),
        "the registration after the reads ran"
    );
    assert_eq!(user_notes(vm.host(), "seen"), ["daemon", "false"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_session_namespaces_are_thrown_away_with_the_scratch_registries() {
    let dir = TestDir::new();
    let config = config_in(
        &dir,
        "rb.providers.register(\"anthropic\")\nrb.permissions.register_mode(\"mine\", { label = \"M\", \
         description = \"d\", default = \"ask\", rules = {} })\n",
        &[],
    );
    let engine = engine_over(config).await;
    let vm = engine.daemon_vm();
    // What the load registered is gone: the registry is empty.
    assert!(
        !rb_tools::permissions::PermissionEngine::new(vm.host().registry()).has_mode("mine"),
        "the scratch registries are dropped"
    );
    // And a later call says why, in place of answering from nothing.
    let error = vm
        .host()
        .eval("return rb.permissions.get_mode('dangerous')")
        .await
        .expect_err("the namespace refuses");
    assert!(
        error.contains("not available after the daemon VM has loaded"),
        "{error}"
    );
    // The providers are live: they work after the load.
    let listed = vm
        .host()
        .eval("return rb.providers.list()")
        .await
        .expect("providers stay live");
    assert!(listed.to_string().contains("anthropic"), "{listed}");
}

#[test]
fn the_daemon_vm_runs_init_then_service_halves_and_their_setup_but_no_plugin_half() {
    let dir = TestDir::new();
    let mut files = vec![
        manifest("probe"),
        manifest("lonely"),
        (
            "probe/plugin/probe.lua".to_string(),
            "error('a plugin/ half never runs in the daemon VM')".to_string(),
        ),
        (
            "probe/service/probe.lua".to_string(),
            "log = { 'service' }\n\
             rb.plugin.setup(function() log[#log + 1] = 'setup' end)"
                .to_string(),
        ),
        (
            "probe/after/plugin/after.lua".to_string(),
            "error('an after/plugin/ half never runs in the daemon VM')".to_string(),
        ),
        (
            "probe/after/service/after.lua".to_string(),
            "log[#log + 1] = 'after service'".to_string(),
        ),
        (
            "lonely/plugin/lonely.lua".to_string(),
            "error('a plugin/ half never runs in the daemon VM')".to_string(),
        ),
    ];
    files.sort();
    let init = "order = { 'init ' .. tostring(rb.vm.scratch) }";
    let config = config_in(&dir, init, &as_refs(&files));
    let vm = crate::script::daemon_vm::DaemonVm::build(
        &config.paths,
        &crate::testing::bundled_plugins(),
        &rb_tools::exec::Exec::local(),
    )
    .expect("the daemon VM builds");
    assert_eq!(vm.problems(), Vec::<String>::new());
    assert_eq!(
        notes(vm.host(), "probe", "log"),
        ["service", "setup", "after service"]
    );
    assert_eq!(user_notes(vm.host(), "order"), ["init false"]);
}

#[test]
fn a_scratch_plugin_that_breaks_costs_the_daemon_nothing() {
    let dir = TestDir::new();
    let files = [
        manifest("fragile"),
        (
            "fragile/plugin/p.lua".to_string(),
            "error('boom in the session half')".to_string(),
        ),
        (
            "fragile/service/s.lua".to_string(),
            "ran = true".to_string(),
        ),
    ];
    let config = config_in(&dir, "", &as_refs(&files));
    let vm = crate::script::daemon_vm::DaemonVm::build(
        &config.paths,
        &crate::testing::bundled_plugins(),
        &rb_tools::exec::Exec::local(),
    )
    .expect("the daemon VM builds");
    // Each session reports its own load where the user looks: the daemon's
    // scratch pass says nothing of it, and the service half still loaded.
    assert_eq!(vm.problems(), Vec::<String>::new());
    let ran: bool = rb_lua::env::env_of(
        vm.host().lua(),
        &rb_lua::Owner::Plugin("fragile".to_string()),
    )
    .unwrap()
    .unwrap()
    .table()
    .get("ran")
    .unwrap();
    assert!(ran);
}

#[test]
fn a_service_half_that_fails_is_a_problem_and_the_rest_loads() {
    let dir = TestDir::new();
    let files = [
        manifest("broken"),
        manifest("fine"),
        (
            "broken/service/s.lua".to_string(),
            "error('boom in the service half')".to_string(),
        ),
        ("fine/service/s.lua".to_string(), "ran = true".to_string()),
    ];
    let config = config_in(&dir, "", &as_refs(&files));
    let vm = crate::script::daemon_vm::DaemonVm::build(
        &config.paths,
        &crate::testing::bundled_plugins(),
        &rb_tools::exec::Exec::local(),
    )
    .expect("the daemon VM builds");
    let problems = vm.problems();
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert!(
        problems[0].contains("broken") && problems[0].contains("boom"),
        "{problems:?}"
    );
    assert!(vm.providers().iter().any(|p| p.name == "anthropic"));
}

#[test]
fn a_daemon_event_is_not_a_session_event_and_the_other_way_round() {
    let dir = TestDir::new();
    let init = r#"
-- A session event registers in the daemon VM and never fires there.
local handle = rb.on("turn.complete", function() end)
dropped = { handle.id }
-- A daemon event registers, and lists.
rb.on("turn.finished", function() end, { priority = 10 })
listed = {}
for _, hook in ipairs(rb.hooks.list()) do listed[#listed + 1] = hook.event end
-- Options a passive event cannot use are refused.
local ok, err = pcall(rb.on, "turn.finished", function() end, { guard = true })
refused = { tostring(ok), tostring(err) }
local ok2, err2 = pcall(rb.on, "no.such.event", function() end)
unknown = { tostring(ok2), tostring(err2) }
"#;
    let vm = {
        let config = config_in(&dir, init, &[]);
        crate::script::daemon_vm::DaemonVm::build(
            &config.paths,
            &crate::testing::bundled_plugins(),
            &rb_tools::exec::Exec::local(),
        )
        .expect("the daemon VM builds")
    };
    assert_eq!(vm.problems(), Vec::<String>::new());
    assert_eq!(user_notes(vm.host(), "listed"), ["turn.finished"]);
    assert!(user_notes(vm.host(), "dropped")[0].ends_with(":dropped"));
    let refused = user_notes(vm.host(), "refused");
    assert_eq!(refused[0], "false");
    assert!(refused[1].contains("guard"), "{refused:?}");
    let unknown = user_notes(vm.host(), "unknown");
    assert!(
        unknown[1].contains("daemon.start") && unknown[1].contains("turn.complete"),
        "the error lists both kinds: {unknown:?}"
    );

    // A session VM takes a daemon event's handler and drops it: the daemon
    // VM runs the same file and keeps it there.
    let session = LuaHost::new().expect("a session host");
    let id: String = session
        .lua()
        .load("return rb.on('turn.finished', function() end).id")
        .eval()
        .expect("a session VM takes a daemon event");
    assert!(id.ends_with(":dropped"), "{id}");
    let error = session
        .lua()
        .load("rb.on('turn.nope', function() end)")
        .exec()
        .expect_err("an unknown event is an error in every VM")
        .to_string();
    assert!(
        error.contains("daemon.start"),
        "the error lists both kinds: {error}"
    );
    let kind: String = session
        .lua()
        .load("return rb.vm.kind")
        .eval()
        .expect("rb.vm");
    assert_eq!(kind, "session");
}

/// A service half's handler hears `turn.finished` with no clients for a
/// headless session, and with one for the session a terminal UI watches.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_service_handler_sees_turn_finished_with_the_clients_attached() {
    let dir = TestDir::new();
    let files = probe(
        r#"rb.on("turn.finished", function(ctx)
  note(string.format("%s clients=%d origin=%s stop=%s", ctx.session_id:sub(1, 4), ctx.clients, ctx.origin, ctx.stop_reason))
end)"#,
    );
    let config = config_in(
        &dir,
        "rb.providers.register(\"anthropic\")\n",
        &as_refs(&files),
    );
    let engine = engine_over(config).await;
    let (provider, _) = FnProvider::new(|_, _| text("done"));
    engine.set_provider_for_test(provider).await;
    let cwd = TestDir::new();

    // A headless run: attached, and not a client.
    let headless = open(&engine, &cwd, SessionOrigin::Headless).await;
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    engine
        .attach_writer_as(&headless, tx, ClientKind::Headless)
        .await
        .expect("attach");
    assert_eq!(engine.session_clients(&headless).await, 0);
    run_turn(&engine, &headless, "go").await;

    // A terminal UI.
    let tui = open(&engine, &cwd, SessionOrigin::Tui).await;
    let (tx, _rx2) = tokio::sync::mpsc::unbounded_channel();
    engine
        .attach_writer_as(&tui, tx, ClientKind::Tui)
        .await
        .expect("attach");
    assert_eq!(engine.session_clients(&tui).await, 1);
    run_turn(&engine, &tui, "go").await;

    engine.settle_daemon_events().await;
    let mut seen = notes(engine.daemon_vm().host(), "probe", "log");
    seen.sort();
    let mut want = vec![
        format!("{} clients=0 origin=headless stop=end_turn", &headless[..4]),
        format!("{} clients=1 origin=tui stop=end_turn", &tui[..4]),
    ];
    want.sort();
    assert_eq!(seen, want);
}

/// A service half's handler hears a client attach and detach, with the
/// client's record: who it is, whether it owns the input, what it views. A
/// headless run is a client of the session here too.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_service_handler_hears_clients_attach_and_detach() {
    let dir = TestDir::new();
    let files = probe(
        r#"rb.on("client.attached", function(ctx)
  note(string.format("+ %s %s kind=%s pid=%d input=%s", ctx.session_id:sub(1, 4), ctx.client.name, ctx.client.kind, ctx.client.pid, tostring(ctx.client.owns_input)))
end)
rb.on("client.detached", function(ctx)
  note(string.format("- %s %s id=%s focus=%s", ctx.session_id:sub(1, 4), ctx.client.name, type(ctx.client.id), tostring(ctx.client.focus)))
end)"#,
    );
    let config = config_in(
        &dir,
        "rb.providers.register(\"anthropic\")\n",
        &as_refs(&files),
    );
    let engine = engine_over(config).await;
    let cwd = TestDir::new();
    let id = open(&engine, &cwd, SessionOrigin::Tui).await;
    let attach = |name: &str, kind: ClientKind, pid: i32| crate::bus::AttachClient {
        kind,
        instance: None,
        pid: Some(pid),
        name: name.to_string(),
    };

    let (tx, _rx1) = tokio::sync::mpsc::unbounded_channel();
    let tui = engine
        .attach_as(&id, tx, attach("tui", ClientKind::Tui, 41))
        .await
        .unwrap();
    let (tx, _rx2) = tokio::sync::mpsc::unbounded_channel();
    let run = engine
        .attach_as(&id, tx, attach("run", ClientKind::Headless, 42))
        .await
        .unwrap();
    engine
        .get_bus(&id)
        .await
        .unwrap()
        .set_focus(run.client_id, Some("child-1".into()));
    engine.release_client(&id, run.client_id).await;
    engine.release_client(&id, tui.client_id).await;
    engine.settle_daemon_events().await;

    let short = &id[..4];
    assert_eq!(
        notes(engine.daemon_vm().host(), "probe", "log"),
        [
            format!("+ {short} tui kind=tui pid=41 input=true"),
            format!("+ {short} run kind=headless pid=42 input=false"),
            format!("- {short} run id=number focus=child-1"),
            format!("- {short} tui id=number focus=nil"),
        ]
    );
}

/// Every client of every session hears that another session became live and
/// that it ended, with no request: a list of live sessions stays current.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clients_hear_of_sessions_going_live_and_ending() {
    let dir = TestDir::new();
    let config = config_in(&dir, "rb.providers.register(\"anthropic\")\n", &[]);
    let engine = engine_over(config).await;
    let cwd = TestDir::new();
    let watched = open(&engine, &cwd, SessionOrigin::Tui).await;
    let (tx, mut inbox) = tokio::sync::mpsc::unbounded_channel();
    engine
        .attach_as(&watched, tx, ClientKind::Tui)
        .await
        .unwrap();
    let heard = |inbox: &mut tokio::sync::mpsc::UnboundedReceiver<Arc<rb_ipc::ServerMessage>>| {
        let mut ids = Vec::new();
        while let Ok(message) = inbox.try_recv() {
            for event in message.to_server_events() {
                match event {
                    ServerEvent::SessionLive { session_id } => ids.push(("live", session_id)),
                    ServerEvent::SessionEnded { session_id } => ids.push(("ended", session_id)),
                    _ => {}
                }
            }
        }
        ids
    };
    assert!(heard(&mut inbox).is_empty(), "its own opening is no news");

    let other = open(&engine, &cwd, SessionOrigin::Headless).await;
    assert_eq!(heard(&mut inbox), [("live", other.clone())]);
    // Opening it again keeps its bus and says nothing.
    engine
        .open_session_with(
            Some(other.clone()),
            "anthropic".to_string(),
            "claude-sonnet-4-5".to_string(),
            cwd.to_string_lossy().into_owned(),
            OpenOptions::default(),
        )
        .await
        .ok();
    assert!(heard(&mut inbox).is_empty());
    engine.close_session(&other).await.unwrap();
    assert_eq!(heard(&mut inbox), [("ended", other)]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_closed_writer_stops_counting_before_the_next_event() {
    let dir = TestDir::new();
    let config = config_in(&dir, "rb.providers.register(\"anthropic\")\n", &[]);
    let engine = engine_over(config).await;
    let cwd = TestDir::new();
    let id = open(&engine, &cwd, SessionOrigin::Tui).await;
    let (tx1, rx1) = tokio::sync::mpsc::unbounded_channel();
    let (tx2, _rx2) = tokio::sync::mpsc::unbounded_channel();
    engine
        .attach_writer_as(&id, tx1, ClientKind::Tui)
        .await
        .unwrap();
    engine
        .attach_writer_as(&id, tx2, ClientKind::Client)
        .await
        .unwrap();
    assert_eq!(engine.session_clients(&id).await, 2);
    // A connection that died without a detach.
    drop(rx1);
    assert_eq!(engine.session_clients(&id).await, 1);
    assert_eq!(engine.session_clients("no-such-session").await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn opening_and_closing_a_session_fire_their_events_with_the_origin() {
    let dir = TestDir::new();
    let files = probe(
        r#"rb.on("session.opened", function(ctx) note("opened " .. ctx.origin .. " " .. ctx.cwd) end)
rb.on("session.closed", function(ctx) note("closed " .. ctx.session_id:sub(1, 4)) end)"#,
    );
    let config = config_in(
        &dir,
        "rb.providers.register(\"anthropic\")\n",
        &as_refs(&files),
    );
    let engine = engine_over(config).await;
    let cwd = TestDir::new();
    let cwd_path = std::fs::canonicalize(&cwd).unwrap();
    let id = open(&engine, &cwd, SessionOrigin::Headless).await;
    engine.close_session(&id).await.unwrap();
    // Closing a session that is not open says nothing.
    engine.close_session(&id).await.unwrap();
    engine.settle_daemon_events().await;
    assert_eq!(
        notes(engine.daemon_vm().host(), "probe", "log"),
        [
            format!("opened headless {}", cwd_path.display()),
            format!("closed {}", &id[..4])
        ]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deleting_a_session_fires_session_deleted() {
    let dir = TestDir::new();
    let files = probe(
        r#"rb.on("session.deleted", function(ctx) note("deleted " .. ctx.session_id:sub(1, 4) .. " " .. ctx.reason) end)"#,
    );
    let config = config_in(
        &dir,
        "rb.providers.register(\"anthropic\")\n",
        &as_refs(&files),
    );
    let engine = engine_over(config).await;
    let (provider, _) = FnProvider::new(|_, _| text("done"));
    engine.set_provider_for_test(provider).await;
    let cwd = TestDir::new();
    let id = open(&engine, &cwd, SessionOrigin::Client).await;
    // The session has a log once a turn ran.
    run_turn(&engine, &id, "go").await;
    engine.delete_session(&id).await.expect("deleted");
    engine.settle_daemon_events().await;
    assert_eq!(
        notes(engine.daemon_vm().host(), "probe", "log"),
        [format!("deleted {} user", &id[..4])]
    );
    // A delete that fails says nothing.
    assert!(engine.delete_session(&id).await.is_err());
    engine.settle_daemon_events().await;
    assert_eq!(notes(engine.daemon_vm().host(), "probe", "log").len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn approval_pending_names_the_calls_and_the_clients_who_can_answer() {
    let dir = TestDir::new();
    let files = probe(
        r#"rb.on("approval.pending", function(ctx)
  local item = ctx.items[1]
  note(string.format("%d item(s), %s %s %s, clients=%d", #ctx.items, item.tool_use_id, item.tool, item.category, ctx.clients))
end)"#,
    );
    let config = config_in(
        &dir,
        "rb.providers.register(\"anthropic\")\n",
        &as_refs(&files),
    );
    let (provider, _) = FnProvider::new(|n, _| match n {
        0 => tool_calls(&[("c1", "shell", json!({ "command": "echo hi" }))]),
        _ => text("done"),
    });
    let s: TestSession = test_session_in(config, provider).await;
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    s.app
        .attach_writer_as(&s.id, tx, ClientKind::Tui)
        .await
        .expect("attach");
    run_turn(&s.app, &s.id, "run it").await;
    s.app.settle_daemon_events().await;
    assert_eq!(
        notes(s.app.daemon_vm().host(), "probe", "log"),
        ["1 item(s), c1 shell execute, clients=1"]
    );
}

/// `test_session` builds its engine over a config it is given, whose
/// directory is the one the daemon VM loads from.
async fn test_session_in(config: AppConfig, provider: Arc<dyn Provider>) -> TestSession {
    test_session(config, provider, "regular", "").await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rb_sessions_reads_the_sessions_and_who_is_attached() {
    let dir = TestDir::new();
    let files = probe(
        r#"rb.on("session.opened", function(ctx)
  local ok, problem = pcall(function()
  local info = rb.sessions.info(ctx.session_id)
  note(string.format("info active=%s clients=%d mode=%s root=%s", tostring(info.active), info.clients, info.mode, tostring(info.root_session_id == ctx.session_id)))
  local rows = rb.sessions.list({ active = true })
  note("listed " .. #rows .. " active=" .. tostring(rows[1].active))
  note("none " .. tostring(rb.sessions.info("00000000-0000-0000-0000-000000000000")))
  local ok, err = pcall(rb.sessions.list, { nonsense = 1 })
  note("refused " .. tostring(ok) .. " " .. (tostring(err):match("unknown option") or "?"))
  end)
  if not ok then note("ERR " .. tostring(problem)) end
end)"#,
    );
    let config = config_in(
        &dir,
        "rb.providers.register(\"anthropic\")\n",
        &as_refs(&files),
    );
    let engine = engine_over(config).await;
    let cwd = TestDir::new();
    let id = open(&engine, &cwd, SessionOrigin::Tui).await;
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    engine
        .attach_writer_as(&id, tx, ClientKind::Tui)
        .await
        .unwrap();
    engine.settle_daemon_events().await;
    let seen = notes(engine.daemon_vm().host(), "probe", "log");
    // The handler may run before the attach lands: the count is 0 or 1, and
    // the rest is fixed.
    assert_eq!(seen.len(), 4, "{seen:?}");
    assert!(
        seen[0] == "info active=true clients=0 mode=regular root=true"
            || seen[0] == "info active=true clients=1 mode=regular root=true",
        "{seen:?}"
    );
    assert_eq!(seen[1], "listed 1 active=true");
    assert_eq!(seen[2], "none nil");
    assert_eq!(seen[3], "refused false unknown option");

    // The same, from the engine: the shape of SessionInfo.
    let info = engine.session_info(&id).await.unwrap().expect("info");
    assert_eq!(info.id, id);
    assert!(info.active);
    assert_eq!(info.clients, 1);
    assert_eq!(info.mode, "regular");
    assert_eq!(info.root_session_id, id);
    assert!(engine.session_info("nope").await.unwrap().is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_busy_empty_session_remains_listed_without_waiting_for_its_record() {
    let dir = TestDir::new();
    let config = config_in(&dir, "rb.providers.register(\"anthropic\")\n", &[]);
    let engine = engine_over(config).await;
    let cwd = TestDir::new();
    let id = open(&engine, &cwd, SessionOrigin::Tui).await;
    let session = engine.get_session(&id).await.unwrap();
    let record = session.lock().await;
    assert!(record.messages.is_empty());
    engine
        .store
        .append_entry(&id, "test", "pending", json!({ "value": 7 }))
        .unwrap();
    let entries = engine.store.entries(&id);
    let listed = tokio::time::timeout(
        Duration::from_secs(5),
        engine.listed_sessions(None, Some(true)),
    )
    .await
    .expect("listing must not await the busy record")
    .unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].summary.id, id);
    assert!(listed[0].active);
    assert_eq!(listed[0].summary.message_count, 0);
    assert_eq!(engine.store.entries(&id), entries);
    let info = tokio::time::timeout(Duration::from_secs(5), engine.session_info(&id))
        .await
        .expect("session info must not await the busy record")
        .unwrap()
        .unwrap();
    assert_eq!(info.id, id);
    assert_eq!(engine.store.entries(&id), entries);
    drop(record);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_list_counts_the_interactive_clients() {
    let dir = TestDir::new();
    let config = config_in(&dir, "rb.providers.register(\"anthropic\")\n", &[]);
    let (provider, _) = FnProvider::new(|_, _| text("done"));
    let s = test_session(config, provider, "regular", "").await;
    // A listed session has a message.
    run_turn(&s.app, &s.id, "go").await;
    let (tx1, _rx1) = tokio::sync::mpsc::unbounded_channel();
    let (tx2, _rx2) = tokio::sync::mpsc::unbounded_channel();
    s.app
        .attach_writer_as(&s.id, tx1, ClientKind::Tui)
        .await
        .unwrap();
    s.app
        .attach_writer_as(&s.id, tx2, ClientKind::Headless)
        .await
        .unwrap();
    let listed = s
        .app
        .list_sessions(&SessionFilter::default())
        .await
        .unwrap();
    let ours = listed.iter().find(|row| row.id == s.id).expect("listed");
    assert_eq!(
        ours.clients, 1,
        "the headless run is attached, not a client"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reload_swaps_the_vm_and_the_old_one_hears_plugin_unload() {
    let dir = TestDir::new();
    let files = probe(
        r#"rb.on("daemon.start", function(ctx) note("start " .. tostring(ctx.version)) end)
rb.on("plugin.unload", function(ctx) note("unload " .. ctx.reason) end)"#,
    );
    let config = config_in(
        &dir,
        "rb.providers.register(\"anthropic\")\n",
        &as_refs(&files),
    );
    let engine = engine_over(config).await;
    engine.announce_daemon_start("1.2.3").await;
    engine.settle_daemon_events().await;
    let old = engine.daemon_vm();
    assert_eq!(notes(old.host(), "probe", "log"), ["start 1.2.3"]);
    assert!(
        !engine
            .providers
            .registry()
            .await
            .iter()
            .any(|p| p.name == "zai-coding" && p.registered)
    );

    // The user registers another provider and reloads.
    write(
        &dir,
        "init.lua",
        "rb.providers.register(\"anthropic\")\nrb.providers.register(\"zai-coding\")\n",
    );
    let events = engine.reload_daemon_scripts().await.expect("reload");
    assert!(matches!(
        events.as_slice(),
        [ServerEvent::DaemonScriptsReloaded { plugins, .. }] if plugins.iter().any(|p| p.name == "probe")
    ));

    // The old VM was told it goes, the new one that it starts.
    assert_eq!(
        notes(old.host(), "probe", "log"),
        ["start 1.2.3", "unload reload"]
    );
    engine.settle_daemon_events().await;
    let new = engine.daemon_vm();
    assert!(!Arc::ptr_eq(&old, &new));
    assert_eq!(notes(new.host(), "probe", "log"), ["start 1.2.3"]);

    // The providers are the new VM's, in the list and in the catalog.
    assert!(
        engine
            .providers
            .registry()
            .await
            .iter()
            .any(|p| p.name == "zai-coding" && p.registered)
    );
    assert!(
        engine
            .model_catalog()
            .providers()
            .iter()
            .any(|p| p.name == "zai-coding" && p.registered)
    );
}

/// A reload of an `init.lua` that raises applies, as a start would: the file
/// stopped at the error, and the VM reports it with file and line.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reload_with_a_config_error_applies_and_reports_it() {
    let dir = TestDir::new();
    let files = probe(r#"rb.on("plugin.unload", function() note("unloaded") end)"#);
    let config = config_in(
        &dir,
        "rb.providers.register(\"anthropic\")\n",
        &as_refs(&files),
    );
    let engine = engine_over(config).await;
    let old = engine.daemon_vm();

    write(
        &dir,
        "init.lua",
        "rb.providers.register(\"anthropic\")\nerror('typo')\nafter_the_error = true\n",
    );
    engine
        .reload_daemon_scripts()
        .await
        .expect("a config error does not refuse the reload");
    assert!(!Arc::ptr_eq(&old, &engine.daemon_vm()));
    let problems = engine.daemon_vm().problems();
    assert!(
        problems
            .iter()
            .any(|p| p.contains("typo") && p.contains("init.lua:2")),
        "{problems:?}"
    );
    engine.settle_daemon_events().await;
    assert_eq!(notes(old.host(), "probe", "log"), ["unloaded"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reload_leaves_the_open_sessions_with_a_working_provider() {
    let dir = TestDir::new();
    let config = config_in(&dir, "rb.providers.register(\"anthropic\")\n", &[]);
    let engine = engine_over(config).await;
    let cwd = TestDir::new();
    let id = open(&engine, &cwd, SessionOrigin::Tui).await;
    let before = engine.providers.selection(&id).await;
    engine.reload_daemon_scripts().await.expect("reload");
    let after = engine.providers.selection(&id).await;
    assert_eq!((&before.name, &before.model), (&after.name, &after.model));
    assert!(
        !Arc::ptr_eq(&before.provider, &after.provider),
        "the provider was built again from the new VM"
    );
    // The session itself is where it was.
    assert!(engine.get_session(&id).await.is_some());
}

/// A handler that never comes back from a Rust function is past the
/// deadline. The watchdog declares the daemon's VM dead, and the daemon
/// builds a fresh one from its files and swaps it in.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dead_daemon_vm_is_replaced_with_a_fresh_one() {
    let dir = TestDir::new();
    let init = r#"
rb.providers.register("anthropic")
rb.on("session.closed", function() __block_ms(3500) end, { timeout_ms = 200 })
"#;
    let config = config_in(&dir, init, &[]);
    let engine = engine_over(config).await;
    engine.announce_daemon_start("1.2.3").await;
    let old = engine.daemon_vm();
    let cwd = TestDir::new();
    let id = open(&engine, &cwd, SessionOrigin::Tui).await;
    engine.close_session(&id).await.unwrap();

    // 200 ms of budget and 2 s of grace later, the VM is dead and replaced.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let now = engine.daemon_vm();
        if !Arc::ptr_eq(&now, &old) {
            assert!(!now.host().is_dead());
            break;
        }
        assert!(Instant::now() < deadline, "the dead VM was never replaced");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(old.host().is_dead());
    // The fresh VM has the providers of the files, and watches for its own
    // death in turn.
    assert!(
        engine
            .daemon_vm()
            .providers()
            .iter()
            .any(|p| p.name == "anthropic" && p.registered)
    );
}

/// Boot accepts a plugin set that has errors of its own: here a user plugin
/// whose `plugin.json` does not parse. A reload must accept what boot did,
/// or `rustbucket serve reload` could never succeed on such a daemon.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reload_goes_through_when_only_the_plugin_set_has_errors() {
    let dir = TestDir::new();
    let mut files = probe(r#"rb.on("plugin.unload", function() note("unloaded") end)"#);
    files.push((
        "broken/plugin.json".to_string(),
        json!({ "name": "broken", "api": 12345 }).to_string(),
    ));
    let config = config_in(
        &dir,
        "rb.providers.register(\"anthropic\")\n",
        &as_refs(&files),
    );
    let engine = engine_over(config).await;
    let old = engine.daemon_vm();
    assert!(
        old.problems().is_empty(),
        "a set error is not a load problem: {:?}",
        old.problems()
    );
    assert!(
        !old.set_errors().is_empty(),
        "the broken manifest is still reported"
    );

    engine
        .reload_daemon_scripts()
        .await
        .expect("a broken manifest of another plugin does not stop a reload");
    assert!(!Arc::ptr_eq(&old, &engine.daemon_vm()));
    assert_eq!(notes(old.host(), "probe", "log"), ["unloaded"]);

    // Nor does an error of the VM's own files.
    write(
        &dir,
        "init.lua",
        "rb.providers.register(\"anthropic\")\nerror('typo')\n",
    );
    let kept = engine.daemon_vm();
    engine
        .reload_daemon_scripts()
        .await
        .expect("a broken init.lua is reported, not refused");
    assert!(!Arc::ptr_eq(&kept, &engine.daemon_vm()));
}

/// Two reloads at once swap one after the other: each VM they replace hears
/// `plugin.unload` once, and the one that stays heard only `daemon.start`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_reloads_at_once_do_not_interleave() {
    let dir = TestDir::new();
    // Slow enough that a second reload would read the same old VM meanwhile.
    let init = r#"
rb.providers.register("anthropic")
log = {}
rb.on("daemon.start", function() log[#log + 1] = "start" end)
rb.on("plugin.unload", function()
  log[#log + 1] = "unload"
  __block_ms(400)
end, { timeout_ms = 5000 })
"#;
    let config = config_in(&dir, init, &[]);
    let engine = engine_over(config).await;
    engine.announce_daemon_start("1.2.3").await;
    engine.settle_daemon_events().await;
    let old = engine.daemon_vm();

    let (first, second) = tokio::join!(
        engine.reload_daemon_scripts(),
        engine.reload_daemon_scripts()
    );
    first.expect("the first reload");
    second.expect("the second reload");
    engine.settle_daemon_events().await;

    assert_eq!(user_notes(old.host(), "log"), ["start", "unload"]);
    let last = engine.daemon_vm();
    assert_eq!(user_notes(last.host(), "log"), ["start"]);
}

/// The dead VM is the only way back, so what boot accepted does not keep it:
/// not a broken manifest, and not an `init.lua` that has gone bad since.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dead_daemon_vm_is_replaced_whatever_boot_tolerated() {
    let dir = TestDir::new();
    let init = r#"
rb.providers.register("anthropic")
rb.on("session.closed", function() __block_ms(3500) end, { timeout_ms = 200 })
"#;
    let files = [(
        "broken/plugin.json".to_string(),
        json!({ "name": "broken", "api": 12345 }).to_string(),
    )];
    let config = config_in(&dir, init, &as_refs(&files));
    let engine = engine_over(config).await;
    engine.announce_daemon_start("1.2.3").await;
    let old = engine.daemon_vm();
    write(&dir, "init.lua", &format!("{init}\nerror('typo')\n"));
    let cwd = TestDir::new();
    let id = open(&engine, &cwd, SessionOrigin::Tui).await;
    engine.close_session(&id).await.unwrap();

    let deadline = Instant::now() + Duration::from_secs(10);
    while Arc::ptr_eq(&engine.daemon_vm(), &old) {
        assert!(Instant::now() < deadline, "the dead VM was never replaced");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(old.host().is_dead());
    assert!(!engine.daemon_vm().host().is_dead());
}

/// Answer every request with a model list that names `model`. The server
/// ends with the test's runtime.
async fn models_server(model: &str) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("address");
    let body = json!({ "data": [{ "id": model }] }).to_string();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let body = body.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                let _ = socket.read(&mut buf).await;
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
                     Connection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(reply.as_bytes()).await;
            });
        }
    });
    format!("http://{addr}/v1")
}

fn local_provider(base_url: &str) -> String {
    format!(
        r#"rb.providers.add({{
  name = "local",
  kind = "openai-compat",
  base_url = "{base_url}",
  default_model = "m-1",
  models = {{ "m-1" }},
}})
"#
    )
}

/// A session on a provider its own project re-declared keeps talking to the
/// project's declaration after the daemon's scripts reload.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reload_rebuilds_a_session_slot_from_the_sessions_own_providers() {
    let dir = TestDir::new();
    let daemon_url = models_server("from-daemon").await;
    let project_url = models_server("from-project").await;
    let init = format!(
        "rb.providers.register(\"anthropic\")\n{}",
        local_provider(&daemon_url)
    );
    let config = config_in(&dir, &init, &[]);
    let paths = config.paths.clone();
    let project = TestDir::new();
    write(&project, ".git/HEAD", "ref: refs/heads/main\n");
    write(
        &project,
        ".rustbucket/init.lua",
        &local_provider(&project_url),
    );
    crate::testing::trust_project(&paths, &project);
    let engine = engine_over(config).await;
    let id = open(&engine, &project, SessionOrigin::Tui).await;
    // The session switches to a provider its project declared again.
    engine
        .set_model(&id, "local/m-1".to_string())
        .await
        .expect("switch to the project's provider");

    let served = |engine: &Arc<Engine>| {
        let engine = engine.clone();
        let id = id.clone();
        async move {
            match engine
                .providers
                .selection(&id)
                .await
                .provider
                .list_models()
                .await
            {
                rb_providers::ModelListing::Listed(list) => list.slugs,
                other => panic!("no model list: {other:?}"),
            }
        }
    };
    assert_eq!(served(&engine).await, ["from-project"]);
    engine.reload_daemon_scripts().await.expect("reload");
    assert_eq!(served(&engine).await, ["from-project"]);
}

async fn assert_session_review_provider(daemon_registration: bool) {
    let dir = TestDir::new();
    let daemon_url = models_server("from-daemon").await;
    let project_url = models_server("from-project").await;
    let mut init = "rb.providers.register(\"anthropic\")\n".to_string();
    if daemon_registration {
        init.push_str(&local_provider(&daemon_url).replace("m-1", "daemon-default"));
    }
    let config = config_in(&dir, &init, &[]);
    let project = TestDir::new();
    write(&project, ".git/HEAD", "ref: refs/heads/main\n");
    write(
        &project,
        ".rustbucket/init.lua",
        &local_provider(&project_url),
    );
    crate::testing::trust_project(&config.paths, &project);
    let engine = engine_over(config).await;
    let id = open(&engine, &project, SessionOrigin::Tui).await;
    let runtime = engine.get_runtime(&id).await.unwrap();
    let state = engine.with_host_values(&id, &runtime).await;
    let reviewer = state.get::<rb_agent::auto::AutoReviewHandle>().unwrap();
    for model in [None, Some("explicit-review-model".to_string())] {
        let target = reviewer
            .0
            .resolve(&rb_schema::auto_review::AutoReviewConfig {
                provider: Some("local".into()),
                model: model.clone(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(target.model, model.as_deref().unwrap_or("m-1"));
        match target.provider.list_models().await {
            rb_providers::ModelListing::Listed(list) => assert_eq!(list.slugs, ["from-project"]),
            other => panic!("review provider did not reach the session endpoint: {other:?}"),
        }
    }
}

#[tokio::test]
async fn auto_reviewer_uses_session_only_provider_registration() {
    assert_session_review_provider(false).await;
}

#[tokio::test]
async fn auto_reviewer_uses_session_same_name_endpoint_override() {
    assert_session_review_provider(true).await;
}

/// A daemon reload starts the new VM's timers when it swaps it in, one made
/// before an error in the file included.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_daemon_reload_starts_the_timers_of_a_file_that_later_fails() {
    let dir = TestDir::new();
    let config = config_in(&dir, "rb.providers.register(\"anthropic\")\n", &[]);
    let init = config.paths.init_lua_path();
    let engine = Arc::new(build_engine(config).expect("engine"));
    let marker = dir.join("daemon-timer-ran");
    let timer = format!(
        "rb.providers.register('anthropic')\nrb.timer.after(1, function() io.open({:?}, 'w'):close() end)",
        marker.to_string_lossy()
    );
    std::fs::write(&init, format!("{timer}\nerror('reported')")).unwrap();
    engine.reload_daemon_scripts().await.expect("reload");
    for _ in 0..200 {
        if marker.exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(marker.exists(), "the swapped-in VM starts its timers");
}

/// `rb.tools` and `rb.commands` belong to the session VM. An `init.lua` that
/// turns a tool or a command off boots the daemon with no problem and
/// reloads it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn turning_a_tool_off_in_init_lua_boots_and_reloads_the_daemon_clean() {
    let dir = TestDir::new();
    let init = "rb.providers.register(\"anthropic\")\n\
                rb.tools.disable(\"todo_write\")\n\
                rb.commands.disable(\"review\")\n";
    let engine = engine_over(config_in(&dir, init, &[])).await;
    let old = engine.daemon_vm();
    assert_eq!(old.problems(), Vec::<String>::new());
    engine.reload_daemon_scripts().await.expect("reload");
    assert!(!Arc::ptr_eq(&old, &engine.daemon_vm()));
    assert_eq!(engine.daemon_vm().problems(), Vec::<String>::new());
}

/// A reload applies whatever its files and plugins got wrong: a broken
/// plugin fails alone, and an init error is reported.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_daemon_reload_applies_plugin_and_config_errors() {
    let dir = TestDir::new();
    let files = [
        manifest("broken"),
        (
            "broken/service/s.lua".to_string(),
            "error('boom in the service half')".to_string(),
        ),
    ];
    let config = config_in(
        &dir,
        "rb.providers.register(\"anthropic\")\n",
        &as_refs(&files),
    );
    let engine = engine_over(config).await;
    let old = engine.daemon_vm();
    assert_eq!(old.problems().len(), 1, "{:?}", old.problems());
    engine.reload_daemon_scripts().await.expect("reload");
    assert!(!Arc::ptr_eq(&old, &engine.daemon_vm()));

    write(
        &dir,
        "init.lua",
        "rb.providers.register(\"anthropic\")\nerror('typo')\n",
    );
    let kept = engine.daemon_vm();
    engine.reload_daemon_scripts().await.expect("reload");
    assert!(!Arc::ptr_eq(&kept, &engine.daemon_vm()));
    let problems = engine.daemon_vm().problems().join("\n");
    assert!(
        problems.contains("typo") && problems.contains("boom"),
        "{problems}"
    );
}
