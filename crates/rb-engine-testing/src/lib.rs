//! Helpers for the engine's tests and for the tests of the crates above it:
//! test configs, a provider driven by a closure, and a live session on its
//! own app.
//!
//! One source, two builds. The crate `rb-engine-testing` compiles this file
//! against the engine's public API, for `rustbucket` and `rb-daemon`. The engine's
//! own unit tests include the same file as `crate::testing` with `#[path]`
//! and `extern crate self as rb_engine`, so the paths below resolve to the
//! engine under test. They cannot depend on the crate: it depends on the
//! engine, and cargo would build the engine a second time for it, with types
//! that differ from the ones the tests name. Everything here goes through
//! items the engine already exports, so no production code carries a test
//! feature.

use anyhow::Result;
use rb_agent::hooks::Hooks;
use rb_agent::session::SessionRecord;
use rb_engine::bus::SessionBus;
use rb_engine::config::AppConfig;
pub use rb_engine::spec_fixtures::{HookScript, RecordingHooks, fake_config_in};
use rb_engine::{Engine, SessionHandle, SessionRuntime};
use rb_ipc::{ApprovalDecision, ServerEvent};
use rb_providers::Provider;
use rb_providers::{ProviderEvent, ProviderEventStream, ProviderRequest, StopReason};
use rb_schema::transcript::{ContentBlock, TranscriptMessage};
use rb_tools::exec::Exec;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

pub use rb_script::testing::{
    REGULAR_WITH_REVIEWER, bundled_plugins, bundled_set, fake_config, fake_config_registering,
    scratch_dir, store_env_key, trust_project,
};

/// The session plugins of [`bundled_set`], as a session opened with no
/// plugin directories of its own gets them. Skills are read from
/// `skill_roots` and the plugins'. The session is locked, as a session the
/// owner did not launch with `--dangerous` is: it has no launch-only mode.
pub fn bundled_session_plugins(
    skill_roots: rb_tools::skills::SkillRoots,
) -> Arc<rb_engine::SessionPlugins> {
    let set = bundled_set();
    let mut skill_roots = skill_roots;
    skill_roots.plugins = set.skill_dirs();
    Arc::new(rb_engine::SessionPlugins {
        set: Arc::new(set),
        dirs: Vec::new(),
        skill_roots,
        discovery: Arc::new(rb_script::plugins::discover::Discovery::of(
            rb_script::testing::bundled_plugins(),
        )),
        ..rb_engine::SessionPlugins::default()
    })
}

/// [`bundled_session_plugins`] for a session the launch unlocked: a test
/// can run it in the launch-only `dangerous` mode.
pub fn unlocked_session_plugins(
    skill_roots: rb_tools::skills::SkillRoots,
) -> Arc<rb_engine::SessionPlugins> {
    let mut plugins = bundled_session_plugins(skill_roots);
    Arc::make_mut(&mut plugins).run = rb_engine::RunAuthority {
        dangerous: true,
        ..rb_engine::RunAuthority::default()
    };
    plugins
}

/// The hooks a test session runs before its Lua handlers: the engine's and
/// the plugins' command hooks, started through `exec`.
pub fn session_hooks(app: &Engine, exec: &Exec) -> Vec<Arc<dyn Hooks>> {
    app.session_hooks_for_test(exec)
}

/// Every process the engine starts, as `program args`, for a test that
/// asserts a code path starts none (a reload starts no second daemon). The
/// processes run as they would without it.
#[derive(Default)]
pub struct SpawnLog {
    started: StdMutex<Vec<String>>,
}

impl SpawnLog {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// The `Exec` that starts processes here and writes them down.
    pub fn exec(self: &Arc<Self>) -> Exec {
        Exec::with_backend(self.clone())
    }

    /// The command lines started so far.
    pub fn started(&self) -> Vec<String> {
        self.started.lock().unwrap().clone()
    }

    /// Whether any started process ran this test binary, which is what a
    /// second daemon would be.
    pub fn started_this_binary(&self) -> bool {
        let me = std::env::current_exe().expect("current exe");
        let me = me.to_string_lossy();
        self.started().iter().any(|line| line.starts_with(&*me))
    }
}

#[async_trait::async_trait]
impl rb_tools::exec::ExecBackend for SpawnLog {
    async fn spawn(
        &self,
        spec: rb_tools::exec::ProcessSpec,
    ) -> Result<Box<dyn rb_tools::exec::ProcessHandle>, rb_tools::exec::ExecError> {
        let args: Vec<String> = spec
            .args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        self.started.lock().unwrap().push(format!(
            "{} {}",
            spec.program.to_string_lossy(),
            args.join(" ")
        ));
        rb_tools::exec::LocalBackend.spawn(spec).await
    }
}

/// [`build_engine`] with `exec` as the engine's `Exec`.
pub fn build_engine_with_exec(config: AppConfig, exec: Exec) -> Result<Engine> {
    rb_script::script::test_bindings::enable();
    Engine::builder(config.paths, config.settings)
        .bundled_plugins(bundled_plugins())
        .image_converter(Arc::new(rb_agent::images::InlineConverter))
        .exec(exec)
        .build()
}

/// [`build_engine_with_exec`] over `bundle` instead of every bundled plugin,
/// for a test that waits for a reload to finish: with the whole runtime the
/// wait would bound the time the plugins take to load, which is the
/// machine's load, not the thing the test asserts.
// Unused in the copy `rb-engine` builds for its own tests: only `rb-daemon`'s
// tests ask for it.
#[allow(dead_code)]
pub fn build_engine_with_exec_over(
    config: AppConfig,
    exec: Exec,
    bundle: Vec<rb_script::plugins::Candidate>,
) -> Result<Engine> {
    rb_script::script::test_bindings::enable();
    Engine::builder(config.paths, config.settings)
        .bundled_plugins(bundle)
        .image_converter(Arc::new(rb_agent::images::InlineConverter))
        .exec(exec)
        .build()
}

/// An engine over a test config's paths and settings.
pub fn build_engine(config: AppConfig) -> Result<Engine> {
    rb_script::script::test_bindings::enable();
    Engine::builder(config.paths, config.settings)
        .bundled_plugins(bundled_plugins())
        .image_converter(Arc::new(rb_agent::images::InlineConverter))
        .build()
}

/// [`build_engine`] with Rust hooks, which run ahead of the Lua handlers in
/// every session.
pub fn build_engine_with_hooks(
    config: AppConfig,
    hooks: Arc<dyn rb_agent::hooks::Hooks>,
) -> Result<Engine> {
    rb_script::script::test_bindings::enable();
    Engine::builder(config.paths, config.settings)
        .bundled_plugins(bundled_plugins())
        .image_converter(Arc::new(rb_agent::images::InlineConverter))
        .hooks(hooks)
        .build()
}

/// Register a stub agent on the given session's runtime registry.
/// With per-session engines, agent definitions are scoped to the
/// session that registered them. Tests must create the session
/// first, then call this helper with its id.
pub async fn register_test_agent(app: &Arc<Engine>, session_id: &str, name: &str) {
    register_test_agent_with_tools(
        app,
        session_id,
        name,
        rb_agent::agents::ToolCapability::None,
    )
    .await;
}

/// [`register_test_agent`] for an agent that may use `tools`.
pub async fn register_test_agent_with_tools(
    app: &Arc<Engine>,
    session_id: &str,
    name: &str,
    tools: rb_agent::agents::ToolCapability,
) {
    use rb_agent::agents::{
        AgentContext, AgentDefinition, AgentModelDefaults, AgentPermissionDefaults, AgentPrompt,
        SpawnAllowList, SpawnCapability,
    };
    let agent = AgentDefinition {
        name: name.to_string(),
        label: name.to_string(),
        description: String::new(),
        prompt: AgentPrompt::Text {
            text: format!("you are {name}"),
        },
        model: AgentModelDefaults::default(),
        tools,
        permission: AgentPermissionDefaults::default(),
        spawn: SpawnCapability {
            allow: SpawnAllowList::None,
            max_depth: 0,
        },
        context: AgentContext::default(),
        output_schema: None,
        limits: Default::default(),
        isolation: Default::default(),
    };
    let runtime = app
        .get_runtime(session_id)
        .await
        .expect("session has runtime");
    let reg = runtime.host.agents_registry();
    reg.lock().unwrap().register_agent(agent).unwrap();
}

type Respond = dyn Fn(usize, &ProviderRequest) -> Vec<ProviderEvent> + Send + Sync;
type Requests = Arc<StdMutex<Vec<ProviderRequest>>>;

/// A provider driven by a closure: `respond(n, request)` returns the events
/// of the n-th response. Every request is recorded, so a test can check what
/// the model was actually sent.
pub struct FnProvider {
    respond: Box<Respond>,
    requests: Requests,
}

impl FnProvider {
    pub fn new(
        respond: impl Fn(usize, &ProviderRequest) -> Vec<ProviderEvent> + Send + Sync + 'static,
    ) -> (Arc<Self>, Requests) {
        let requests: Requests = Arc::new(StdMutex::new(Vec::new()));
        let provider = Arc::new(Self {
            respond: Box::new(respond),
            requests: requests.clone(),
        });
        (provider, requests)
    }
}

#[async_trait::async_trait]
impl Provider for FnProvider {
    async fn send(&self, request: ProviderRequest) -> Result<ProviderEventStream> {
        let events = {
            let mut requests = self.requests.lock().unwrap();
            let events = (self.respond)(requests.len(), &request);
            requests.push(request);
            events
        };
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let _ = tx.send(Ok(ProviderEvent::MessageStart));
        for event in events {
            let _ = tx.send(Ok(event));
        }
        Ok(Box::pin(rb_providers::ChannelStream::new(rx)))
    }
}

/// A response in which the model calls tools: `(id, tool, input)` each.
pub fn tool_calls(calls: &[(&str, &str, serde_json::Value)]) -> Vec<ProviderEvent> {
    let mut events = Vec::new();
    for (id, name, input) in calls {
        events.push(ProviderEvent::ToolUseStart {
            id: id.to_string(),
            name: name.to_string(),
        });
        events.push(ProviderEvent::ToolUseDelta {
            id: id.to_string(),
            partial_json: input.to_string(),
        });
        events.push(ProviderEvent::ToolUseStop { id: id.to_string() });
    }
    events.push(ProviderEvent::MessageStop {
        stop_reason: StopReason::ToolUse,
        usage: None,
    });
    events
}

/// A response in which the model answers in text and ends the turn.
pub fn text(text: &str) -> Vec<ProviderEvent> {
    vec![
        ProviderEvent::TextDelta {
            text: text.to_string(),
        },
        ProviderEvent::MessageStop {
            stop_reason: StopReason::EndTurn,
            usage: None,
        },
    ]
}

/// One live session on its own app: record, permission runtime, bus, and a
/// scripted provider in the active slot.
pub struct TestSession {
    pub app: Arc<Engine>,
    pub id: String,
    pub handle: SessionHandle,
    /// The session's working directory (canonical).
    pub work: PathBuf,
    /// Where the runtime's Lua hooks log each firing, one line per call.
    hook_log: PathBuf,
}

/// Build a [`TestSession`] in permission mode `mode`. Its runtime loads Lua
/// hooks that log every `tool.call`, `tool.result`, and `turn.complete` firing,
/// and `extra_lua`, as the user's `init.lua`: what it changes of the modes
/// and rules the plugins register applies once they have loaded.
pub async fn test_session(
    config: AppConfig,
    provider: Arc<dyn Provider>,
    mode: &str,
    extra_lua: &str,
) -> TestSession {
    test_session_with_hooks(config, provider, mode, extra_lua, None).await
}

/// [`test_session`] on an engine built with `hooks`, Rust hooks that run
/// ahead of the Lua handlers.
pub async fn test_session_with_hooks(
    config: AppConfig,
    provider: Arc<dyn Provider>,
    mode: &str,
    extra_lua: &str,
    hooks: Option<Arc<dyn Hooks>>,
) -> TestSession {
    test_session_on(
        config,
        |config| match hooks {
            Some(hooks) => build_engine_with_hooks(config, hooks),
            None => build_engine(config),
        },
        provider,
        mode,
        extra_lua,
    )
    .await
}

/// [`test_session`] on an engine whose sessions with a provider of kind
/// `kind` run their turns on `backend`.
pub async fn test_session_with_backend(
    config: AppConfig,
    provider: Arc<dyn Provider>,
    mode: &str,
    kind: &str,
    backend: Arc<dyn rb_agent::backend::TurnBackend>,
) -> TestSession {
    test_session_on(
        config,
        |config| {
            Engine::builder(config.paths, config.settings)
                .bundled_plugins(bundled_plugins())
                .image_converter(Arc::new(rb_agent::images::InlineConverter))
                .turn_backend(kind, backend)
                .build()
        },
        provider,
        mode,
        "",
    )
    .await
}

/// [`test_session`] on the engine `build` makes of the config, for a test
/// that sets something on the builder (the `Exec`, say).
pub async fn test_session_on(
    config: AppConfig,
    build: impl FnOnce(AppConfig) -> Result<Engine>,
    provider: Arc<dyn Provider>,
    mode: &str,
    extra_lua: &str,
) -> TestSession {
    test_session_with_init(config, build, provider, mode, "", extra_lua).await
}

/// [`test_session_on`] with `init_lua` as the user's `init.lua`, which runs
/// before the plugins: the place for a spec.
pub async fn test_session_with_init(
    config: AppConfig,
    build: impl FnOnce(AppConfig) -> Result<Engine>,
    provider: Arc<dyn Provider>,
    mode: &str,
    init_lua: &str,
    extra_lua: &str,
) -> TestSession {
    // A session that runs in the launch-only mode is one the launch unlocked.
    let unlocked = mode == rb_tools::permissions::registry::DANGEROUS_MODE;
    test_session_with_init_unlocking(config, build, provider, mode, init_lua, extra_lua, unlocked)
        .await
}

/// [`test_session_with_hooks`] for a session the launch unlocked, whatever
/// mode it runs in: a test of what a request for `dangerous` does there.
pub async fn test_session_with_hooks_unlocked(
    config: AppConfig,
    provider: Arc<dyn Provider>,
    mode: &str,
    extra_lua: &str,
    hooks: Option<Arc<dyn Hooks>>,
) -> TestSession {
    test_session_with_init_unlocking(
        config,
        |config| match hooks {
            Some(hooks) => build_engine_with_hooks(config, hooks),
            None => build_engine(config),
        },
        provider,
        mode,
        "",
        extra_lua,
        true,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn test_session_with_init_unlocking(
    config: AppConfig,
    build: impl FnOnce(AppConfig) -> Result<Engine>,
    provider: Arc<dyn Provider>,
    mode: &str,
    init_lua: &str,
    extra_lua: &str,
    unlocked: bool,
) -> TestSession {
    rb_script::script::test_bindings::enable();
    let work = std::fs::canonicalize(scratch_dir()).expect("canonicalize");

    let data_dir = config.paths.data_dir.clone();
    let hook_log = data_dir.join("hooks.log");
    // A directory of its own: a reload reads the config dir's init.lua, and
    // these files must not leak into it.
    let hook_dir = data_dir.join("hook-config");
    let init = hook_dir.join("init.lua");
    std::fs::create_dir_all(&hook_dir).expect("hook config dir");
    // Sessions open in `regular` and `auto` has a reviewer, as with every
    // test config; `init_lua` may say otherwise.
    let mut source = format!("{REGULAR_WITH_REVIEWER}{init_lua}\n");
    source.push_str(&format!(
        r#"
local function log(line)
  local f = assert(io.open({hook_log:?}, "a"))
  f:write(line, "\n")
  f:close()
end
rb.on("tool.call", function(ctx)
  log("tool.call " .. ctx.tool .. " " .. ctx.tool_use_id)
end)
rb.on("tool.result", function(ctx)
  log("tool.result " .. ctx.tool .. " " .. ctx.tool_use_id .. " " .. (ctx.is_error and "error" or "success"))
end)
rb.on("turn.complete", function(ctx)
  log("turn.complete " .. ctx.stop_reason)
end)
{extra_lua}
"#
    ));
    std::fs::write(&init, source).expect("write hook init");

    let app = Arc::new(build(config).expect("build_engine"));
    app.adopt_vm_watch_for_test();
    app.set_provider_for_test(provider).await;

    let session = SessionRecord::new("anthropic", "claude-sonnet-4-5", &work.to_string_lossy());
    let id = session.id.clone();
    // Production opens a persisted session before admitting durable input.
    app.store()
        .save(&session)
        .await
        .expect("persist test session");
    app.insert_session_for_test(session).await;
    let handle = app.get_session(&id).await.expect("session handle");

    let mut runtime = SessionRuntime::with_hooks(
        &init,
        None,
        // The session's own `Exec`, as a session of the daemon has, so the
        // wrappers its scripts register reach the command hooks.
        |_, exec| session_hooks(&app, exec),
        app.exec_for_test(),
        if unlocked {
            unlocked_session_plugins(app.paths_for_test().skill_roots())
        } else {
            bundled_session_plugins(app.paths_for_test().skill_roots())
        },
    )
    .expect("SessionRuntime::with_hooks");
    assert!(
        runtime.config_errors.is_empty(),
        "hook init must load: {:?}",
        runtime.config_errors
    );
    app.wire_runtime_for_test(&mut runtime, &id, &work);
    runtime.set_mode(mode.to_string()).await;
    app.insert_runtime_for_test(&id, Arc::new(runtime)).await;
    app.insert_bus_for_test(&id, Arc::new(SessionBus::new(&id)))
        .await;

    TestSession {
        app,
        id,
        handle,
        work,
        hook_log,
    }
}

pub fn drain(mut rx: tokio::sync::mpsc::UnboundedReceiver<ServerEvent>) -> Vec<ServerEvent> {
    let mut events = Vec::new();
    while let Ok(event) = rx.try_recv() {
        events.push(event);
    }
    events
}

impl TestSession {
    pub fn hook_lines(&self) -> Vec<String> {
        std::fs::read_to_string(&self.hook_log)
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    /// Run a user turn through `send_message`, the way the daemon does: the
    /// turn's events, then the approval request it returned, if any.
    pub async fn send(&self, message: &str, cancel: CancellationToken) -> Vec<ServerEvent> {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let approval = self
            .app
            .clone()
            .send_message(
                &self.id,
                vec![ContentBlock::Text {
                    text: message.to_string(),
                }],
                tx,
                cancel,
            )
            .await
            .expect("send_message");
        let mut events = drain(rx);
        events.extend(approval);
        events
    }

    /// Answer the pending batch through `handle_batch_approval`, the way the
    /// daemon does: held tools come out of the stash.
    pub async fn answer(
        &self,
        decisions: HashMap<String, ApprovalDecision>,
    ) -> (Result<()>, Vec<ServerEvent>) {
        let held = self
            .app
            .held_tools()
            .lock()
            .await
            .remove(&self.id)
            .unwrap_or_default();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let result = self
            .app
            .clone()
            .handle_batch_approval(&self.id, decisions, held, tx, CancellationToken::new())
            .await;
        let mut events = drain(rx);
        let result = result.map(|approval| events.extend(approval));
        (result, events)
    }

    /// Every result recorded for `tool_use_id`, as `(output, is_error)`.
    pub async fn results_of(&self, tool_use_id: &str) -> Vec<(String, bool)> {
        results_in(&self.handle.lock().await.messages, tool_use_id)
    }

    /// The one result recorded for `tool_use_id`. Panics on none or several:
    /// a call has exactly one result.
    pub async fn result_of(&self, tool_use_id: &str) -> (String, bool) {
        let mut results = self.results_of(tool_use_id).await;
        assert_eq!(
            results.len(),
            1,
            "expected exactly one result for {tool_use_id}, got {results:?}"
        );
        results.remove(0)
    }

    pub async fn pending_approval_count(&self) -> usize {
        self.app
            .pending_approvals()
            .lock()
            .await
            .values()
            .filter(|pending| pending.session_id == self.id)
            .count()
    }
}

pub fn results_in(messages: &[TranscriptMessage], tool_use_id: &str) -> Vec<(String, bool)> {
    messages
        .iter()
        .flat_map(|m| m.content.iter())
        .filter_map(|block| match block {
            ContentBlock::ToolResult {
                tool_use_id: id,
                output,
                is_error,
                ..
            } if id == tool_use_id => Some((output.clone(), *is_error)),
            _ => None,
        })
        .collect()
}

pub async fn wait_for_file(path: &Path) {
    for _ in 0..1000 {
        if path.exists() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("{} never appeared", path.display());
}
