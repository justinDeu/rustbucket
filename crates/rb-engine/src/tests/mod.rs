//! The engine's unit tests, one file per group. They stay inside the crate
//! because they reach crate-private state (`providers`,
//! `sessions`). The helpers other crates' tests use are in
//! `crate::testing`.

use crate::bus;
use crate::bus::SessionBus;
use crate::config::AppConfig;
use crate::config::providers::{ProviderConfig, ProviderSource};
use crate::providers::ProviderSlot;
use crate::testing::{
    build_engine, fake_config, fake_config_registering, register_test_agent, scratch_dir,
};
use crate::{
    Engine, ModelListing, MonitorCall, OpenOptions, ServedCall, ServedEnd, SessionActivity,
    SessionRuntime, TurnRunner, TurnWork,
};
use anyhow::{Result, anyhow};
use rb_agent::agents::{SpawnRequest, SpawnResult};
use rb_agent::hooks::{HookBus, Hooks};
use rb_agent::host::{PendingApproval, ProviderHandle};
use rb_agent::session::SessionRecord;
use rb_agent::session::index::SessionFilter;
use rb_agent::session::store::SessionStore;
use rb_agent::turn::{
    AskPolicy, EventSink, HeldCall, ModelParams, RunTurnOptions, TurnInput, TurnLimits, TurnMeta,
    TurnOutcome, TurnSetup, run_turn_with_options,
};
use rb_ipc::{ApprovalDecision, ApprovalScope, AskAction, ServerEvent};
use rb_providers::{OutputLimit, Provider, ReasoningEffort};
use rb_schema::hook::{PromptSubmitResult, SessionSource, SessionStartCtx};
use rb_schema::session::ExportFormat;
use rb_schema::transcript::{ContentBlock, Role, TranscriptMessage};
use rb_testing::TestDir;
use rb_tools::exec::Exec;
use rb_tools::permissions::{AllowSource, PermissionEngine, ToolName};
use rb_tools::scope::ScopeNeed;
use rb_tools::{Tool, ToolSet, ToolState};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

mod actor;
mod approval;
mod ask;
mod ask_tool;
mod backends;
mod close_reload;
mod commands;
mod config_follow;
mod config_models;
mod context_window;
mod daemon_vm;
mod dangerous_mode;
mod default_mode;
mod exec;
mod git_status;
mod grants;
mod handoff_owners;
mod hooks;
mod images;
mod jobs;
mod lifetime;
mod live;
mod locking;
mod lua_host_api;
mod lua_session;
mod lua_tools;
mod mcp;
mod mode_persistence;
mod mode_persistence_extra;
mod model_overrides;
mod monitors;
mod permission_answers;
mod plan_mode;
mod plugin_channel;
mod plugins;
mod prompt;
mod provider_wiring;
mod providers;
mod rewind;
mod run_options;
mod runtime;
mod script_handoff;
mod script_reload;
mod served;
mod session_log;
mod session_options;
mod sessions;
mod small_model;
mod snapshots;
mod spawn;
mod status;
mod steering;
mod stream;
mod teams;
mod tool_exec;
mod trust;
mod turn_loop;
mod user_settings;
mod workspace;
mod worktrees;

/// The setup the tests that call `run_turn_with_options` directly share:
/// the given provider, tools, directory, model, engine and mode, with no
/// hooks, no agents, compaction off, and a token nobody cancels. A test
/// sets the fields it varies with struct update syntax.
fn test_turn_setup(
    provider: ProviderHandle,
    tools: ToolSet,
    cwd: std::path::PathBuf,
    model: String,
    engine: Arc<PermissionEngine>,
    mode: String,
) -> TurnSetup {
    TurnSetup {
        provider,
        tools,
        state: ToolState::for_session(),
        gate: engine,
        ask: AskPolicy::Pause,
        hooks: Arc::new(rb_agent::hooks::NoHooks),
        prompt: Default::default(),
        model: ModelParams {
            model,
            ..ModelParams::default()
        },
        mode,
        live_mode: None,
        live_policy_key: None,
        live_auth_revision: None,
        cwd,
        session_id: String::new(),
        limits: TurnLimits::default(),
        context: Arc::new(rb_agent::context::CompactingPolicy {
            settings: Default::default(),
        }),
        active_agent: None,
        cancel: CancellationToken::new(),
    }
}

/// A stand-in for the engine's `spawn` tool: shared like it, it answers each
/// call with what `answer` makes of the call's input.
struct FakeSpawn<F> {
    descriptor: rb_tools::ToolDescriptor,
    answer: F,
}

#[async_trait::async_trait]
impl<F, Fut> Tool for FakeSpawn<F>
where
    F: Fn(serde_json::Value) -> Fut + Send + Sync,
    Fut: std::future::Future<Output = rb_tools::ToolOutput> + Send,
{
    fn descriptor(&self) -> &rb_tools::ToolDescriptor {
        &self.descriptor
    }

    async fn run(
        &self,
        input: serde_json::Value,
        _ctx: &rb_tools::ToolContext,
    ) -> rb_tools::ToolOutput {
        (self.answer)(input).await
    }
}

/// The engine's built-in tools plus a fake `spawn` that answers with
/// `answer`.
fn tools_with_fake_spawn<F, Fut>(app: &Engine, answer: F) -> ToolSet
where
    F: Fn(serde_json::Value) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = rb_tools::ToolOutput> + Send + 'static,
{
    let spawn: Arc<dyn Tool> = Arc::new(FakeSpawn {
        descriptor: rb_tools::ToolDescriptor {
            name: "spawn".to_string(),
            description: "Spawn a child agent.".to_string(),
            input_schema: serde_json::json!({ "type": "object" }),
            category: rb_tools::ToolCategory::Execute,
            permission: rb_tools::ToolPermissionSpec {
                category: rb_tools::ToolCategory::Execute,
                params: vec![],
            },
            concurrency: rb_tools::Concurrency::Shared,
        },
        answer,
    });
    app.tools()
        .iter()
        .map(|(_, tool)| tool.clone())
        .chain([spawn])
        .collect()
}

/// Minimal provider that emits a single text turn ending in EndTurn.
/// Lets `run_turn` complete without a network call so we can exercise
/// `spawn_child` end to end in a test.
struct EchoProvider;

#[async_trait::async_trait]
impl Provider for EchoProvider {
    async fn send(
        &self,
        _request: rb_providers::ProviderRequest,
    ) -> Result<rb_providers::ProviderEventStream> {
        use rb_providers::{ProviderEvent, StopReason};
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let _ = tx.send(Ok(ProviderEvent::MessageStart));
        let _ = tx.send(Ok(ProviderEvent::TextDelta {
            text: "ack".to_string(),
        }));
        let _ = tx.send(Ok(ProviderEvent::MessageStop {
            stop_reason: StopReason::EndTurn,
            usage: None,
        }));
        Ok(Box::pin(rb_providers::ChannelStream::new(rx)))
    }
}

/// Replace the Engine's provider slot with our fake. Reaches into
/// the lock directly — only acceptable in tests.
async fn install_echo_provider(app: &Arc<Engine>) {
    app.providers
        .set_default_provider(Arc::new(EchoProvider))
        .await;
}

/// [`fake_config`] in a directory that goes away with the returned guard.
/// Stop a daemon and wait for what it left behind. A session's lock is held
/// by the store, and the store outlives the engine while a delayed flush
/// (`EngineSessions::flush_soon`) still holds a handle to it. The wait ends
/// when this is the last handle, so the lock is free and a second engine over
/// the same data can resume the session. It waits on that state and not for a
/// fixed time, and fails the test if the flush does not drain.
pub(super) async fn restart_daemon(first: Arc<Engine>) {
    let store = first.store();
    drop(first);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while Arc::strong_count(&store) > 1 {
        assert!(
            std::time::Instant::now() < deadline,
            "the stopped daemon still holds {} handles on its store",
            Arc::strong_count(&store) - 1
        );
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
}

pub(super) fn held_config() -> (tempfile::TempDir, AppConfig) {
    let dir = tempfile::tempdir().expect("temp dir");
    let config =
        crate::testing::fake_config_in(dir.path(), &["anthropic", "zai", "openai-chatgpt"]);
    (dir, config)
}

/// Test helper: install a SessionRuntime for `session_id` so the
/// session counts as "open" for the per-session engine model. Used
/// by tests that bypass `open_session` (which would otherwise be
/// the only thing that creates a runtime).
pub(super) async fn install_test_runtime(app: &Arc<Engine>, session_id: &str) {
    // As `open_session` does: the engine schedules the sessions whose
    // stores take news.
    app.adopt_vm_watch();
    // Point at a global init.lua that does not exist so the runtime carries
    // only the bundled plugins' modes — hermetic, no env reads.
    let no_global_init = scratch_dir().join("init.lua");
    let rt = SessionRuntime::with_hooks(
        &no_global_init,
        None,
        |_, exec| crate::testing::session_hooks(app, exec),
        app.exec.clone(),
        // Unlocked, so a test may run the session in the launch-only mode.
        crate::testing::unlocked_session_plugins(app.paths.skill_roots()),
    )
    .expect("SessionRuntime::with_hooks");
    app.bind_session_api(&rt.host, session_id);
    app.sessions
        .insert_runtime(session_id.to_string(), Arc::new(rt))
        .await;
}

/// Lua for a function `gated(ms)` that writes the file `started`, sleeps
/// `ms` and then waits until the file `gate` exists. A test opens the gate
/// once it has seen what must happen while the caller waits.
pub(super) fn gated_lua(started: &std::path::Path, gate: &std::path::Path) -> String {
    format!(
        r#"
        local function gated(ms)
          io.open({started:?}, "w"):close()
          rb.async.sleep(ms)
          while true do
            local open = io.open({gate:?})
            if open then
              open:close()
              return
            end
            rb.async.sleep(10)
          end
        end
        "#
    )
}
