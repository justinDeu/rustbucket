//! An agent in-process: the turn loop with no daemon, no socket and no Lua.
//!
//! A host builds an [`Agent`] once from a provider, a model, tools and a
//! gate, then runs turns against its own sessions and store. Each run yields
//! the turn's events as they happen and ends with the [`TurnOutcome`].

use crate::context::{ContextPolicy, PassThrough};
use crate::hooks::{Hooks, NoHooks};
use crate::host::ProviderHandle;
use crate::prompt::SessionPrompt;
use crate::session::{SessionLog, SessionRecord};
use crate::turn::{
    AskPolicy, EventSink, ModelParams, RunTurnOptions, TurnInput, TurnLimits, TurnOutcome,
    TurnSetup, run_turn_with_options,
};
use anyhow::{Result, anyhow};
use rb_schema::event::TurnEvent;
use rb_schema::transcript::{Role, TranscriptMessage, UserInput};
use rb_tools::{ToolGate, ToolSet, ToolState};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// A turn loop configured once and run against any session.
///
/// The system prompt is assembled on the first run and replayed by later
/// runs, so the provider's prompt cache keeps hitting. It and the tool state
/// (the read cache, the skills loaded) belong to one session: a host that
/// runs several sessions builds one agent per session, which costs a few
/// reference counts.
pub struct Agent {
    provider: ProviderHandle,
    model: ModelParams,
    tools: ToolSet,
    gate: Arc<dyn ToolGate>,
    ask: AskPolicy,
    hooks: Arc<dyn Hooks>,
    prompt: Arc<SessionPrompt>,
    state: ToolState,
    mode: String,
    limits: TurnLimits,
    context: Arc<dyn ContextPolicy>,
    /// Notes the host queued for the next request.
    notes: crate::inject::InjectQueue,
}

impl Agent {
    /// Put a note in front of the model with the next request of a run: on
    /// its own message after the pending tail, from `host`. The notes of a
    /// host's `context_inject` hook need no queue; this is for news the
    /// host learns between requests.
    pub fn inject(&self, note: rb_schema::hook::NoteSpec) {
        self.notes
            .push(rb_schema::hook::Note::from_source("host", note), false);
    }

    pub fn builder() -> AgentBuilder {
        AgentBuilder::default()
    }

    /// Run one turn of `session`: append `input` as the user's message, save
    /// it, and let the model answer until it stops calling tools, a call
    /// waits for approval, or `cancel` fires.
    pub fn run<'a>(
        &'a self,
        session: &'a mut SessionRecord,
        store: &'a dyn SessionLog,
        input: UserInput,
        cancel: CancellationToken,
    ) -> AgentRun<'a> {
        let (sender, events) = mpsc::unbounded_channel::<TurnEvent>();
        let sink = EventSink::from(sender);
        let turn = async move {
            let message = TranscriptMessage::new(Role::User, input.into_blocks());
            session.messages.push(message.clone());
            session.touch();
            store.save(session).await?;
            sink.send(TurnEvent::MessageAdded { message });

            let setup = self.setup(session, cancel);
            run_turn_with_options(
                &setup,
                session,
                store,
                sink,
                TurnInput::Continue,
                RunTurnOptions {
                    inject: crate::turn::InjectOptions {
                        queue: Some(self.notes.clone()),
                        ..Default::default()
                    },
                    ..RunTurnOptions::default()
                },
            )
            .await
        };
        AgentRun {
            turn: Some(Box::pin(turn)),
            outcome: None,
            events,
        }
    }

    fn setup(&self, session: &SessionRecord, cancel: CancellationToken) -> TurnSetup {
        TurnSetup {
            provider: self.provider.clone(),
            tools: self.tools.clone(),
            state: self.state.clone(),
            gate: self.gate.clone(),
            ask: self.ask,
            hooks: self.hooks.clone(),
            prompt: self.prompt.clone(),
            model: self.model.clone(),
            mode: self.mode.clone(),
            live_mode: None,
            live_policy_key: None,
            live_auth_revision: None,
            cwd: PathBuf::from(session.working_dir.as_deref().unwrap_or(".")),
            session_id: session.id.clone(),
            limits: self.limits,
            context: self.context.clone(),
            active_agent: None,
            cancel,
        }
    }
}

type TurnFuture<'a> = Pin<Box<dyn Future<Output = Result<TurnOutcome>> + Send + 'a>>;

/// One running turn of an [`Agent`]. Read its events with [`AgentRun::next`],
/// then take the outcome with [`AgentRun::finish`].
pub struct AgentRun<'a> {
    turn: Option<TurnFuture<'a>>,
    outcome: Option<Result<TurnOutcome>>,
    events: mpsc::UnboundedReceiver<TurnEvent>,
}

impl AgentRun<'_> {
    /// The next event of the turn, in the order the loop sent them. `None`
    /// once the turn has ended and every event it sent was read.
    pub async fn next(&mut self) -> Option<TurnEvent> {
        loop {
            if let Ok(event) = self.events.try_recv() {
                return Some(event);
            }
            let Self {
                turn,
                outcome,
                events,
            } = self;
            let running = turn.as_mut()?;
            tokio::select! {
                biased;
                event = events.recv() => match event {
                    Some(event) => return Some(event),
                    None => *outcome = Some(running.await),
                },
                result = running.as_mut() => *outcome = Some(result),
            }
            *turn = None;
        }
    }

    /// How the turn ended. Runs it to its end first if it is still going,
    /// dropping the events nobody read.
    pub async fn finish(mut self) -> Result<TurnOutcome> {
        if let Some(turn) = self.turn.take() {
            return turn.await;
        }
        self.outcome
            .take()
            .unwrap_or_else(|| Err(anyhow!("the turn's outcome was already taken")))
    }
}

/// Builds an [`Agent`]. A provider, a model and a gate are required. The
/// rest defaults to no tools, asks that pause, no hooks, the `regular` mode,
/// no turn limit, a fresh prompt with no config directory, and no
/// compaction.
#[derive(Default)]
pub struct AgentBuilder {
    provider: Option<ProviderHandle>,
    model: Option<ModelParams>,
    tools: Option<ToolSet>,
    gate: Option<Arc<dyn ToolGate>>,
    ask: AskPolicy,
    hooks: Option<Arc<dyn Hooks>>,
    prompt: Option<Arc<SessionPrompt>>,
    mode: Option<String>,
    limits: TurnLimits,
    context: Option<Arc<dyn ContextPolicy>>,
}

impl AgentBuilder {
    pub fn provider(mut self, provider: ProviderHandle) -> Self {
        self.provider = Some(provider);
        self
    }

    pub fn model(mut self, model: ModelParams) -> Self {
        self.model = Some(model);
        self
    }

    /// The tools the model may call: a snapshot of the host's registry.
    pub fn tools(mut self, tools: ToolSet) -> Self {
        self.tools = Some(tools);
        self
    }

    /// Judges every tool call before it runs.
    pub fn gate(mut self, gate: Arc<dyn ToolGate>) -> Self {
        self.gate = Some(gate);
        self
    }

    /// What a call the gate would ask about does. A headless host passes
    /// [`AskPolicy::Deny`], so the model reads why the call did not run.
    pub fn ask(mut self, ask: AskPolicy) -> Self {
        self.ask = ask;
        self
    }

    pub fn hooks(mut self, hooks: Arc<dyn Hooks>) -> Self {
        self.hooks = Some(hooks);
        self
    }

    /// The system prompt to assemble and replay.
    pub fn prompt(mut self, prompt: Arc<SessionPrompt>) -> Self {
        self.prompt = Some(prompt);
        self
    }

    /// The permission mode the gate judges calls in.
    pub fn mode(mut self, mode: impl Into<String>) -> Self {
        self.mode = Some(mode.into());
        self
    }

    pub fn limits(mut self, limits: TurnLimits) -> Self {
        self.limits = limits;
        self
    }

    /// How the transcript becomes the request, and when it compacts.
    pub fn context(mut self, context: Arc<dyn ContextPolicy>) -> Self {
        self.context = Some(context);
        self
    }

    pub fn build(self) -> Result<Agent> {
        Ok(Agent {
            provider: self
                .provider
                .ok_or_else(|| anyhow!("an agent needs a provider"))?,
            model: self
                .model
                .ok_or_else(|| anyhow!("an agent needs a model"))?,
            gate: self.gate.ok_or_else(|| anyhow!("an agent needs a gate"))?,
            tools: self.tools.unwrap_or_default(),
            ask: self.ask,
            hooks: self.hooks.unwrap_or_else(|| Arc::new(NoHooks)),
            prompt: self.prompt.unwrap_or_default(),
            state: ToolState::for_session(),
            mode: self.mode.unwrap_or_else(|| "regular".to_string()),
            limits: self.limits,
            context: self.context.unwrap_or_else(|| Arc::new(PassThrough)),
            notes: Default::default(),
        })
    }
}
