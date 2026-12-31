//! Turns: what a turn needs, resolved once from the session id, and the one
//! lifecycle every turn runs through.

use crate::compaction::TurnCompaction;
use crate::providers::ProviderSlot;
use crate::script::LuaHost;
use crate::{Engine, SessionRuntime};
use anyhow::{Result, anyhow};
use rb_agent::hooks::Hooks;
use rb_agent::host::{ProviderHandle, SessionHandle};
use rb_agent::session::SessionLog;
use rb_agent::turn::{
    AskPolicy, ModelParams, RunTurnOptions, TurnInput, TurnLimits, TurnMeta, TurnSetup,
};
use rb_ipc::ServerEvent;
use rb_providers::{OutputLimit, ReasoningEffort};
use rb_tools::permissions::PermissionEngine;
use rb_tools::{ToolSet, ToolState};
use std::sync::Arc;
use tokio::sync::mpsc::UnboundedSender;
use tokio_util::sync::CancellationToken;

mod backends;
mod goal;
mod inbox;
pub(crate) mod queue;
mod runner;
mod schedule;
pub(crate) mod slot;
mod submit;

pub use backends::TurnBackends;
pub(crate) use goal::GoalRun;
pub(crate) use inbox::Inbox;
#[cfg(test)]
pub(crate) use queue::MAX_WAITING;
pub use queue::QueueItem;
pub(crate) use queue::Queues;
pub use runner::{TurnRunner, TurnWork};
pub(crate) use schedule::Started;
pub use slot::TurnSlot;
pub(crate) use slot::{SlotKind, TurnSlots};
pub use submit::{SWAP_NOTE, Submission};

/// A reload replaces the runtime rather than mutating the gate captured by
/// a turn. An old gate must not review or execute calls after that swap.
struct CurrentRuntimeGate {
    runtime: Arc<SessionRuntime>,
    inner: Arc<dyn rb_tools::ToolGate>,
}

#[async_trait::async_trait]
impl rb_tools::ToolGate for CurrentRuntimeGate {
    async fn check(
        &self,
        call: &rb_tools::GateCall<'_>,
        ctx: &rb_tools::GateContext<'_>,
    ) -> Result<rb_tools::GateDecision> {
        if self.runtime.is_retired() && (ctx.mode == "auto" || self.runtime.mode_now() == "auto") {
            return Ok(rb_tools::GateDecision::Deny {
                reason: "permission policy changed; retry under the current rules".into(),
            });
        }
        self.inner.check(call, ctx).await
    }
}

/// What a [`TurnContext`] is resolved for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ContextFor {
    /// A turn of the session's model.
    Turn,
    /// A call of an MCP client, which runs the session's own tools and does
    /// not wait for the session's MCP servers to start.
    Served,
    /// The tool list an MCP client reads. Only descriptors are wanted, so
    /// the session itself is not read: its lock belongs to a running turn
    /// for as long as the turn lasts, and `cwd` and `workspace_roots` stay
    /// empty.
    ServedList,
}

impl ContextFor {
    fn with_mcp_tools(self) -> bool {
        self == Self::Turn
    }

    fn reads_session(self) -> bool {
        self != Self::ServedList
    }
}

/// Snapshot of the shared resources a user turn needs, resolved once from a
/// session id. Every turn-driving `Engine` method (`send_message`,
/// `handle_batch_approval`) opens with the same session/runtime/provider/
/// tools/mode/store lookups; `resolve_turn_context` performs them in one
/// place. After it returns, the only lock still held is the per-session
/// mutex (via `session`), so other sessions can run their turns in parallel.
pub(crate) struct TurnContext {
    pub session: SessionHandle,
    pub provider: ProviderHandle,
    /// Who runs the turn: the backend registered for the kind of the
    /// session's provider entry, or the loop of `rb-agent`.
    pub backend: Arc<dyn rb_agent::backend::TurnBackend>,
    pub tools: ToolSet,
    /// The session's tool state. See [`SessionRuntime::tool_state`].
    pub tool_state: ToolState,
    pub permission_engine: Arc<PermissionEngine>,
    /// The session's Lua host: its agents registry names who the session's
    /// spawn tools may start.
    pub host: Arc<LuaHost>,
    /// The session's hooks: the engine's Rust hooks, its command hooks and
    /// the Lua handlers.
    pub hooks: Arc<dyn Hooks>,
    /// How many times `turn.complete` hooks may keep one turn going.
    pub max_continuations: u32,
    pub mode: String,
    pub runtime: Arc<SessionRuntime>,
    /// Where the turn saves the session.
    pub log: Arc<dyn SessionLog>,
    pub provider_name: String,
    pub model: String,
    pub cwd: std::path::PathBuf,
    /// The session's workspace roots when the turn starts, which the children
    /// it spawns start with.
    pub workspace_roots: Vec<rb_schema::session::WorkspaceRoot>,
    /// The session's system prompt handle; see [`SessionRuntime::system_prompt`].
    pub system_prompt: Arc<rb_agent::prompt::SessionPrompt>,
    /// Tool-output cap (issue #99); see
    /// [`crate::config::Settings::max_tool_result_chars`].
    pub max_tool_result_chars: usize,
    /// The session's own directory for oversized tool output and job logs.
    pub tool_output_dir: std::path::PathBuf,
    /// The session's blob directory, where its images live.
    pub blob_dir: std::path::PathBuf,
    /// Whether the session's model reads images, and what its provider takes
    /// of them.
    pub images: rb_agent::images::ImagePolicy,
    /// Output-token budget for the session's model. See
    /// [`Engine::output_limit`].
    pub output_limit: OutputLimit,
    /// What the session's model costs, to book each response against the
    /// session.
    pub pricing: rb_providers::models::types::ModelPricing,
    /// The config's reasoning effort, for turns whose session and agent
    /// name none.
    pub reasoning_effort: ReasoningEffort,
    /// Choice captured before the turn takes the session lock. A child
    /// can inherit it while the turn waits for that child.
    pub session_effort: Option<ReasoningEffort>,
    /// The user's Lua bounds on the session's model's reasoning.
    pub effort_policy: Option<rb_providers::models::overrides::EffortPolicy>,
    /// Compaction settings for the session's model. See
    /// [`Engine::compaction_settings`].
    pub compaction: rb_agent::context::compact::CompactionSettings,
    /// Where a turn reads its model's context window at each compaction
    /// check, so a served window that lands mid-turn applies.
    pub model_catalog: Arc<rb_providers::models::merge::ModelCatalog>,
    /// Limits a non-interactive client set for the session.
    pub limits: TurnLimits,
    pub ask: AskPolicy,
    /// The agent definition the session's own turns run as, when a client
    /// chose one with `SetRunOptions`.
    pub lead_agent: Option<rb_agent::agents::AgentDefinition>,
    /// What the session's queue holds for the turn: the messages that join it.
    pub(crate) steer: Arc<queue::SteerView>,
}

impl TurnContext {
    /// The setup of a turn for `session_id` in this context, cancelled by
    /// `cancel`. Compaction goes through `CompactingPolicy` for every
    /// session, by way of [`TurnCompaction`]: with automatic compaction off it
    /// still builds the request from the latest boundary a manual `/compact`
    /// left.
    pub(crate) fn turn_setup(&self, session_id: &str, cancel: CancellationToken) -> TurnSetup {
        let mut state = self.tool_state.clone();
        // The cap a spawn result's `output` is cut to, so the payload's JSON
        // is never the thing a cut lands inside.
        state.insert(crate::spawn::SpawnResultCap(self.max_tool_result_chars));
        TurnSetup {
            provider: self.provider.clone(),
            tools: self.tools.clone(),
            state,
            gate: self.permission_engine.clone(),
            ask: self.ask,
            hooks: self.hooks.clone(),
            prompt: self.system_prompt.clone(),
            model: ModelParams {
                provider: self.provider_name.clone(),
                model: self.model.clone(),
                output_limit: self.output_limit,
                reasoning_effort: self.reasoning_effort,
                effort_policy: self.effort_policy.clone(),
                pricing: self.pricing.clone(),
                images: self.images,
            },
            mode: self.mode.clone(),
            live_mode: Some(Arc::new({
                let runtime = self.runtime.clone();
                move || runtime.mode_now()
            })),
            // `top_level_setup` sets the guarded key; without it the turn's
            // policy key falls back to the live mode.
            live_policy_key: None,
            // Only a review verdict records the revision: a steer must defer
            // the call it reviewed, never refuse calls no reviewer judged.
            live_auth_revision: Some(Arc::new({
                let queue = self.steer.queue.clone();
                move || queue.auth_revision()
            })),
            cwd: self.cwd.clone(),
            session_id: session_id.to_string(),
            limits: self.limits,
            context: Arc::new(TurnCompaction {
                settings: self.compaction.clone(),
                catalog: self.model_catalog.clone(),
                provider: self.provider_name.clone(),
                model: self.model.clone(),
            }),
            active_agent: None,
            cancel,
        }
    }
}

impl Engine {
    /// The setup of a top-level session's turn: [`TurnContext::turn_setup`]
    /// with the tools the engine serves for the session (spawning agents,
    /// jobs, monitors) and, in the turn's tool state, where the session sits
    /// in the agent tree and its job registry.
    pub(crate) fn lead_turn_setup(
        self: &Arc<Self>,
        context: &TurnContext,
        session_id: &str,
        cancel: CancellationToken,
    ) -> TurnSetup {
        self.top_level_setup(context, session_id, cancel, true)
    }

    /// [`Engine::lead_turn_setup`], where `lead` says whether the session's
    /// model is the caller. Only the model gets the tools whose work outlives
    /// the call and reports back to it (background agents, monitors).
    pub(crate) fn top_level_setup(
        self: &Arc<Self>,
        context: &TurnContext,
        session_id: &str,
        cancel: CancellationToken,
        lead: bool,
    ) -> TurnSetup {
        let mut setup = context.turn_setup(session_id, cancel);
        setup.gate = Arc::new(CurrentRuntimeGate {
            runtime: context.runtime.clone(),
            inner: setup.gate.clone(),
        });
        let runtime = context.runtime.clone();
        // The policy key names the mode of the session's live runtime, and
        // nothing else. The owner's input revision is deliberately not part
        // of it: a steer changes what the owner wants, not what the policy
        // allows, so it defers the one call a reviewer judged for it (the
        // revision the proofs hold) and refuses nothing else.
        setup.live_policy_key = Some(Arc::new(move || {
            // Asked of the runtime itself, not of the registry: a `try_read`
            // of the registry fails while any session's runtime is being
            // inserted or removed, and a key of "policy-unavailable" in that
            // window refused a call whose mode had not changed.
            if runtime.is_retired() {
                return "policy-unavailable".into();
            }
            runtime.mode_now()
        }));
        let mut spawn = rb_agent::agents::SpawnContext::top_level(
            session_id,
            (&context.provider_name, &context.model),
            &context.mode,
            crate::spawn::mode_leniencies(&context.permission_engine),
            self.spawns.options(&context.host).max_depth as u8,
        );
        spawn.effort = context.session_effort.or_else(|| {
            context
                .lead_agent
                .as_ref()
                .and_then(|agent| agent.model.reasoning_effort)
        });
        setup.tools = self.session_tools(&spawn, &context.host, lead, &context.tools);
        // The in-process spawn backend installs its own session's job handle.
        // A call served to an external client has no owner for jobs.
        if lead {
            setup.state.insert(self.sessions.origin(session_id));
            let log_dir = context.tool_output_dir.join("jobs");
            setup.state.insert(self.jobs_handle(log_dir));
        }
        setup.active_agent = context.lead_agent.clone();
        setup.state.insert(spawn);
        setup
            .state
            .insert(crate::spawn::SessionRoots(context.workspace_roots.clone()));
        setup
    }
}

impl Engine {
    /// The backend that runs turns of `session_id`, which talks to
    /// `provider_name`: the one registered for the kind of that provider's
    /// entry. The entry comes from the session's own registry, so a project
    /// that declares a provider is judged by its entry.
    pub(crate) async fn turn_backend_for(
        &self,
        session_id: &str,
        provider_name: &str,
    ) -> Arc<dyn rb_agent::backend::TurnBackend> {
        let kind = match self.providers_for_session(session_id).await {
            Ok(providers) => providers
                .iter()
                .find(|entry| entry.name == provider_name)
                .map(|entry| entry.kind.as_str().to_string()),
            Err(_) => None,
        };
        self.turn_backends.for_kind(kind.as_deref())
    }

    /// Resolve the shared resources a turn needs for `session_id`, snapshotting
    /// them into a `TurnContext`. Errors if the session has no record or no
    /// permission runtime. After this returns, the only retained lock is the
    /// per-session mutex inside `session`, so sibling sessions stay unblocked.
    pub(crate) async fn resolve_turn_context(&self, session_id: &str) -> Result<TurnContext> {
        self.resolve_context(session_id, ContextFor::Turn).await
    }

    /// [`Engine::resolve_turn_context`] for what `purpose` needs of the
    /// session.
    pub(crate) async fn resolve_context(
        &self,
        session_id: &str,
        purpose: ContextFor,
    ) -> Result<TurnContext> {
        let session = self
            .get_session(session_id)
            .await
            .ok_or_else(|| anyhow!("unknown session"))?;
        let runtime = self
            .get_runtime(session_id)
            .await
            .ok_or_else(|| anyhow!("session has no permission runtime"))?;
        // The session's own provider and model, or the daemon's default.
        let ProviderSlot {
            provider,
            name: provider_name,
            model,
        } = self.providers.selection(session_id).await;
        let backend = self.turn_backend_for(session_id, &provider_name).await;
        let tools = if purpose.with_mcp_tools() {
            self.tools_with_mcp(session_id).await
        } else {
            self.tools()
        };
        let permission_engine = runtime.engine.clone();
        let host = runtime.host.clone();
        let hooks = runtime.hooks.clone();
        let tool_state = self.with_host_values(session_id, &runtime).await;
        let system_prompt = runtime.system_prompt.clone();
        let mode = runtime.current_mode().await;
        let log = self.session_log();
        let (cwd, workspace_roots, blob_dir, session_effort) = if purpose == ContextFor::Served {
            // A served call can run while the turn owns the record. Use the
            // same published workspace authority as live delegation.
            let dirs = host.session_dirs(session_id);
            if let Some(cwd) = dirs.first() {
                let roots = dirs
                    .iter()
                    .skip(1)
                    .map(|dir| rb_schema::session::WorkspaceRoot {
                        path: dir.path.to_string_lossy().to_string(),
                        access: if dir.writable {
                            rb_schema::session::RootAccess::ReadWrite
                        } else {
                            rb_schema::session::RootAccess::Read
                        },
                    })
                    .collect();
                (
                    cwd.path.clone(),
                    roots,
                    self.store.blob_dir(session_id),
                    self.session_choice_now(session_id).flatten(),
                )
            } else {
                let sess = session.try_lock().map_err(|_| {
                    anyhow!("session workspace is unavailable while its turn is running")
                })?;
                let cwd = sess
                    .working_dir
                    .as_deref()
                    .ok_or_else(|| anyhow!("session has no working directory"))?;
                (
                    std::path::PathBuf::from(cwd),
                    sess.workspace_roots.clone(),
                    self.store.blob_dir_of(&sess),
                    sess.reasoning_effort,
                )
            }
        } else if purpose.reads_session() {
            let sess = session.lock().await;
            (
                std::path::PathBuf::from(sess.working_dir.as_deref().unwrap_or(".")),
                sess.workspace_roots.clone(),
                self.store.blob_dir_of(&sess),
                sess.reasoning_effort,
            )
        } else {
            (
                std::path::PathBuf::new(),
                Vec::new(),
                std::path::PathBuf::new(),
                None,
            )
        };
        let (max_tool_result_chars, reasoning_effort) = self
            .settings
            .read(|s| (s.max_tool_result_chars, s.reasoning_effort))
            .await;
        let max_tool_result_chars = runtime
            .host
            .configured_tool_result_chars(max_tool_result_chars);
        let max_continuations = runtime
            .host
            .configured_continuations(rb_agent::turn::DEFAULT_MAX_CONTINUATIONS);
        let tool_output_dir = self.store.tool_output_dir(session_id);
        let images = self.image_policy(&provider_name, &model);
        let output_limit = self.output_limit(&provider_name, &model).await;
        let pricing = self.model_catalog().pricing(&provider_name, &model);
        let effort_policy = self.model_catalog().effort_policy(&provider_name, &model);
        let compaction = self
            .compaction_settings(session_id, &provider_name, &model)
            .await;
        let limits = runtime.turn_limits();
        let ask = runtime.ask_policy();
        let lead_agent = runtime.lead_agent();
        let steer = Arc::new(queue::SteerView {
            session_id: session_id.to_string(),
            queue: self.session_queue(session_id).await,
            bus: self.get_bus(session_id).await,
        });
        Ok(TurnContext {
            session,
            provider,
            backend,
            tools,
            tool_state,
            permission_engine,
            host,
            hooks,
            max_continuations,
            mode,
            runtime,
            log,
            provider_name,
            model,
            cwd,
            workspace_roots,
            system_prompt,
            max_tool_result_chars,
            tool_output_dir,
            blob_dir,
            images,
            output_limit,
            pricing,
            reasoning_effort,
            session_effort,
            effort_policy,
            compaction,
            model_catalog: self.model_catalog(),
            limits,
            ask,
            lead_agent,
            steer,
        })
    }

    /// What a lead session's turn runs with besides its setup: the session's
    /// notes and the tool output cap.
    pub(crate) fn lead_turn_options(
        self: &Arc<Self>,
        session_id: &str,
        context: &TurnContext,
        turn: TurnMeta,
    ) -> RunTurnOptions {
        let mut inject = self.inject_options(
            &context.host,
            session_id,
            &context.provider_name,
            &context.model,
        );
        inject.steer = Some(context.steer.clone());
        RunTurnOptions {
            inject,
            // An agent definition limits the tools the model sees. A session
            // with none sees all of them.
            visible_tools: context
                .lead_agent
                .as_ref()
                .and_then(|agent| rb_agent::agents::spawn::intersect_tool_visibility(None, agent)),
            max_tool_result_chars: context.max_tool_result_chars,
            tool_output_dir: context.tool_output_dir.clone(),
            turn,
            blob_dir: Some(context.blob_dir.clone()),
            image_converter: self.image_converter.clone(),
            run_turns: None,
            auto_budget: Default::default(),
            pause_before_request: None,
            boundary_stop: Some(self.lifecycle.boundary_stop.clone()),
            request_guard: crate::development::request_guard(&self.lifecycle),
        }
    }

    /// Run a turn of `session_id` from `input`, with no new user message:
    /// a wake, opened by the notes queued for it.
    pub async fn run_turn_in(
        self: Arc<Self>,
        session_id: &str,
        sink: UnboundedSender<ServerEvent>,
        cancel_token: CancellationToken,
        mut turn: TurnMeta,
        input: TurnInput,
    ) -> Result<Option<ServerEvent>> {
        let context = self.resolve_turn_context(session_id).await?;
        let setup = self.lead_turn_setup(&context, session_id, cancel_token);
        turn.max_continuations = context.max_continuations;
        let options = self.lead_turn_options(session_id, &context, turn);
        let outcome = context
            .backend
            .run(
                &setup,
                &mut *context.session.lock().await,
                context.log.as_ref(),
                sink.into(),
                input,
                options,
            )
            .await?;
        Ok(self.record_turn_outcome(session_id, outcome).await)
    }

    /// What a request to `provider`/`model` does with images.
    pub(crate) fn image_policy(
        &self,
        provider: &str,
        model: &str,
    ) -> rb_agent::images::ImagePolicy {
        rb_agent::images::ImagePolicy {
            vision: self.model_catalog().supports_vision(provider, model),
            limits: self.model_catalog().image_limits(provider),
        }
    }

    /// The output-token budget for requests to `provider`/`model`: the
    /// model's documented maximum from the registry, and the default to
    /// request (the user's `max_output_tokens` when set).
    pub(crate) async fn output_limit(&self, provider: &str, model: &str) -> OutputLimit {
        let configured = self.settings.read(|s| s.max_output_tokens).await;
        self.model_catalog()
            .output_limit(provider, model, configured)
    }
}
