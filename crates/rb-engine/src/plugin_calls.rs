//! What the scripts' `rb.notify`, `rb.model.complete` and `rb.spawn.run` ask
//! of the engine (`script::SessionHost`).
//!
//! The Lua bindings check their arguments and the plugin's capabilities. The
//! engine does the rest: it finds the session's provider, runs the request,
//! books what it cost and starts the child under the same limits as the
//! model's own `spawn`.

use crate::Engine;
use crate::script::api::host::{
    CompleteRequest, Completed, ModelChoice, Notice, SpawnDone, SpawnRun,
};
use futures_util::StreamExt;
use rb_agent::agents::SpawnRequest;
use rb_agent::agents::{SpawnContext, SpawnSurface};
use rb_ipc::ServerEvent;
use rb_providers::{ProviderEvent, ProviderMessage, ProviderRequest, SystemBlock};
use rb_schema::transcript::ContentBlock;
use rb_schema::usage::Usage;
use std::path::PathBuf;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

impl Engine {
    /// Show `notice` to the clients of `session`. Called from a VM's thread,
    /// so it never waits for a lock the daemon's tasks may hold: a bus map
    /// that is being changed this instant gets the send through the lock the
    /// ordinary way.
    pub(crate) fn notify_plugin(&self, session: &str, source: &str, notice: Notice) {
        let event = ServerEvent::PluginNotice {
            session_id: Some(session.to_string()),
            source: source.to_string(),
            title: notice.title,
            text: notice.text,
            level: notice.level,
            desktop: notice.desktop,
        };
        let registry = self.sessions.clone();
        let found = registry
            .try_buses()
            .map(|buses| buses.get(session).cloned());
        match found {
            Some(Some(bus)) => bus.send(event),
            Some(None) => {}
            None => {
                let session = session.to_string();
                if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                    runtime.spawn(async move {
                        let bus = registry.bus(&session).await;
                        if let Some(bus) = bus {
                            bus.send(event);
                        }
                    });
                }
            }
        }
    }

    /// One request to a model for plugin `owner`, with no tools and none of
    /// the session's conversation. Its usage is booked to `session_id` when
    /// the session's record is next free.
    pub(crate) async fn plugin_complete(
        self: &Arc<Self>,
        session_id: &str,
        owner: &str,
        request: CompleteRequest,
    ) -> Result<Completed, String> {
        let slot = self.providers.selection(session_id).await;
        let catalog = self.model_catalog();
        let mut tier_effort = None;
        let (provider, name, model) = match &request.model {
            ModelChoice::Session => (slot.provider.clone(), slot.name.clone(), slot.model.clone()),
            ModelChoice::Small => {
                if let Some((name, model, effort)) = self.small_tier(session_id, &slot).await {
                    tier_effort = effort;
                    let provider = self
                        .resolve_provider(&slot, &name, &model)
                        .await
                        .map_err(|e| format!("the small model is not usable: {e:#}"))?;
                    (provider, name, model)
                } else {
                    (slot.provider.clone(), slot.name.clone(), slot.model.clone())
                }
            }
            ModelChoice::Named(named) => {
                let (name, model) = named
                    .split_once('/')
                    .ok_or_else(|| format!("{named:?} is not <provider>/<model>"))?;
                if !self
                    .providers
                    .registry()
                    .await
                    .iter()
                    .any(|p| p.name == name)
                {
                    return Err(format!("no provider named {name:?} is registered"));
                }
                let provider = self
                    .resolve_provider(&slot, name, model)
                    .await
                    .map_err(|e| format!("{named} is not usable: {e:#}"))?;
                (provider, name.to_string(), model.to_string())
            }
        };
        let provider_request = ProviderRequest {
            model: model.clone(),
            system: request
                .system
                .iter()
                .map(|text| SystemBlock {
                    text: text.clone(),
                    cache: false,
                })
                .collect(),
            messages: request
                .messages
                .iter()
                .map(|(role, text)| ProviderMessage {
                    role: *role,
                    content: vec![ContentBlock::Text { text: text.clone() }],
                })
                .collect(),
            max_tokens: Some(request.max_tokens),
            reasoning_effort: request
                .reasoning
                .or(tier_effort)
                .unwrap_or(rb_providers::ReasoningEffort::Off),
            ..Default::default()
        };
        let exchange = async {
            let mut stream = provider
                .send(provider_request)
                .await
                .map_err(|e| format!("{e:#}"))?;
            let mut text = String::new();
            let mut usage = Usage::default();
            while let Some(event) = stream.next().await {
                match event.map_err(|e| format!("{e:#}"))? {
                    ProviderEvent::TextDelta { text: delta } => text.push_str(&delta),
                    ProviderEvent::MessageStop {
                        usage: Some(done), ..
                    } => usage = done,
                    ProviderEvent::MessageStop { .. } => break,
                    _ => {}
                }
            }
            Ok::<_, String>((text, usage))
        };
        let (text, usage) = match tokio::time::timeout(request.timeout, exchange).await {
            Ok(result) => result?,
            Err(_) => {
                return Err(format!(
                    "the model did not answer within {} ms",
                    request.timeout.as_millis()
                ));
            }
        };
        let pricing = catalog.pricing(&name, &model);
        let cost_usd = pricing.cost(&usage);
        let engine = self.clone();
        let (session, owner, booked) = (session_id.to_string(), owner.to_string(), usage.clone());
        let (provider_name, model_name) = (name.clone(), model.clone());
        tokio::spawn(async move {
            engine
                .book_plugin_usage(
                    &session,
                    &owner,
                    &provider_name,
                    &model_name,
                    pricing,
                    &booked,
                )
                .await;
        });
        Ok(Completed {
            text,
            usage,
            provider: name,
            model,
            cost_usd,
        })
    }

    /// Add what a plugin's request used to the session's total, once the
    /// record is free: a turn holds it for its whole run, and a hook that
    /// asked for the request is part of that turn. Then clients hear a
    /// usage update with the new total.
    async fn book_plugin_usage(
        &self,
        session_id: &str,
        owner: &str,
        provider: &str,
        model: &str,
        pricing: rb_schema::usage::ModelPricing,
        usage: &Usage,
    ) {
        let Some(handle) = self.get_session(session_id).await else {
            return;
        };
        let bus = self.get_bus(session_id).await;
        let mut record = handle.lock().await;
        let spend = record.book_response(provider, model, &pricing, usage);
        record.touch();
        if let Err(error) = self.log.save(&record).await {
            tracing::warn!(session_id, %error, "plugin model usage was not saved");
        }
        let event = ServerEvent::UsageUpdated {
            turn: usage.clone(),
            session_total: record.usage_total.clone(),
            last_context_tokens: record.last_context_tokens,
            session_cost: record.cost_usd,
            breakdown: record.context_breakdown.clone(),
            spend: Some(spend),
        };
        // Publish this snapshot before another turn can update the record.
        if let Some(bus) = bus {
            bus.send(event);
        }
        drop(record);
        tracing::info!(
            target: "rustbucket::plugin",
            session_id,
            %owner,
            provider,
            model,
            input_tokens = usage.input_tokens,
            output_tokens = usage.output_tokens,
            "a plugin's model request was booked to the session"
        );
    }

    /// Where `session_id` sits in the agent tree: a child's own context, or a
    /// top-level session's.
    async fn script_spawn_context(&self, session_id: &str) -> anyhow::Result<SpawnContext> {
        match self.spawns.context_of(session_id) {
            Some(context) => Ok(context),
            None => self.top_level_spawn_context(session_id).await,
        }
    }

    /// Run a child agent of `session_id` for a script and wait for it, under
    /// the same limits as the model's `spawn`. The child is cancelled when
    /// `cancel` fires. The parent's record is never waited for: the callback
    /// may run inside the turn that holds it.
    pub(crate) async fn spawn_for_script(
        self: &Arc<Self>,
        session_id: &str,
        run: SpawnRun,
        cancel: CancellationToken,
    ) -> Result<SpawnDone, String> {
        let describe = |e: anyhow::Error| format!("{e:#}");
        let parent = self
            .script_spawn_context(session_id)
            .await
            .map_err(describe)?;
        let runtime = self
            .get_runtime(session_id)
            .await
            .ok_or_else(|| format!("session {session_id} has no permission runtime"))?;
        let base = runtime
            .working_dir
            .clone()
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        let cwd = match &run.cwd {
            Some(cwd) if std::path::Path::new(cwd).is_absolute() => PathBuf::from(cwd),
            Some(cwd) => base.join(cwd),
            None => base,
        };
        let workspace_roots = match self.get_session(session_id).await {
            Some(handle) => handle
                .try_lock()
                .map(|record| record.workspace_roots.clone())
                .unwrap_or_default(),
            None => Vec::new(),
        };
        let (mut provider_override, mut model_override) = (None, run.model.clone());
        if let Some(named) = &run.model
            && let Some((provider, model)) = named.split_once('/')
            && self
                .providers
                .registry()
                .await
                .iter()
                .any(|p| p.name == provider)
        {
            provider_override = Some(provider.to_string());
            model_override = Some(model.to_string());
        }
        let request = SpawnRequest {
            write_refusals: Default::default(),
            parent_session_id: session_id.to_string(),
            agent: run.agent,
            task: run.task,
            title: None,
            cwd,
            mode_override: run.mode,
            provider_override,
            model_override,
            effort: run.effort,
            surface: SpawnSurface::Inline,
            workspace_roots,
            parent_tool_use_id: None,
            output_schema: run.output_schema,
            isolation: None,
        };
        let result = self
            .clone()
            .spawn_foreground_on(&parent, request, cancel, run.backend.as_deref())
            .await
            .map_err(describe)?;
        Ok(SpawnDone {
            text: result.output,
            is_error: result.is_error,
            child_session_id: result.child_session_id,
            agent: result.agent,
            result: result.result,
            changes: result.changes,
        })
    }
}
