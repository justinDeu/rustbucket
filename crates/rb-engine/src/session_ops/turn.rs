//! The user's turns in a session, and the options of a headless client.

use crate::bus::SessionBus;
use crate::{Engine, QueueItem, Refusal, TurnContext};
use anyhow::{Result, anyhow};
use rb_agent::turn::{AskPolicy, TurnInput, TurnMeta};
use rb_ipc::{AskAction, ServerEvent};
use rb_schema::hook::{PromptSubmitCtx, PromptSubmitResult, TurnOrigin};
use rb_schema::transcript::{ContentBlock, Role, TranscriptMessage};
use std::sync::Arc;
use tokio::sync::mpsc::UnboundedSender;
use tokio_util::sync::CancellationToken;

impl Engine {
    /// Append the user's message to `session_id` and run the turn that
    /// answers it. Returns the approval request the turn paused on, if it
    /// did, for the caller to announce once the turn slot is free: a client
    /// that answers sooner is refused as "turn in progress".
    pub async fn send_message(
        self: Arc<Self>,
        session_id: &str,
        content: Vec<ContentBlock>,
        sink: UnboundedSender<ServerEvent>,
        cancel_token: CancellationToken,
    ) -> Result<Option<ServerEvent>> {
        let origin = crate::hooks::origin_of(&content);
        let turn = TurnMeta {
            origin,
            ..TurnMeta::default()
        };
        self.send_message_in(session_id, content, sink, cancel_token, turn)
            .await
    }

    /// [`Engine::send_message`] as the turn `turn`, whose id and origin the
    /// hooks are told. The turn's `max_continuations` comes from the config.
    pub async fn send_message_in(
        self: Arc<Self>,
        session_id: &str,
        content: Vec<ContentBlock>,
        sink: UnboundedSender<ServerEvent>,
        cancel_token: CancellationToken,
        turn: TurnMeta,
    ) -> Result<Option<ServerEvent>> {
        self.run_user_turn(session_id, content, None, None, sink, cancel_token, turn)
            .await
    }

    /// Only the daemon's owner-checked request and verified owner injection
    /// may call this. Commands and child tasks use `send_message_in` instead.
    pub async fn send_owner_message_in(
        self: Arc<Self>,
        session_id: &str,
        content: Vec<ContentBlock>,
        owner_text: String,
        sink: UnboundedSender<ServerEvent>,
        cancel_token: CancellationToken,
        turn: TurnMeta,
    ) -> Result<Option<ServerEvent>> {
        self.run_user_turn(
            session_id,
            content,
            None,
            Some(owner_text),
            sink,
            cancel_token,
            turn,
        )
        .await
    }

    /// The turn that answers the user message `content`. A message from the
    /// session's queue is `queued`: the hooks screened it when it was
    /// admitted, it keeps the id it was given, and it leaves the queue once
    /// the transcript holds it.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn run_user_turn(
        self: Arc<Self>,
        session_id: &str,
        content: Vec<ContentBlock>,
        queued: Option<QueueItem>,
        owner_text: Option<String>,
        sink: UnboundedSender<ServerEvent>,
        cancel_token: CancellationToken,
        mut turn: TurnMeta,
    ) -> Result<Option<ServerEvent>> {
        // A VM the watchdog gave up on is replaced before the turn uses it.
        self.adopt_vm_watch();
        self.replace_dead_vm(session_id, None).await;
        // Snapshot all the shared resources we need. After this block the
        // only lock we hold is the per-session mutex, so other sessions
        // can run their own turns in parallel.
        let context = self.resolve_turn_context(session_id).await?;
        let mut setup = self.lead_turn_setup(&context, session_id, cancel_token);
        if let Some(caps) = queued.as_ref().and_then(|item| item.diagrams) {
            setup.state.insert(caps);
            if caps.review
                && caps.scenes()
                && setup.model.images.vision
                && self.image_converter.is_some()
                && setup.tools.get("preview_excalidraw").is_none()
            {
                setup.tools = setup
                    .tools
                    .iter()
                    .map(|(_, t)| t.clone())
                    .chain([rb_tools::diagrams::preview_tool()])
                    .collect();
            }
        }
        let settings = (
            context.provider_name.clone(),
            context.model.clone(),
            context.mode.clone(),
        );
        turn.max_continuations = context.max_continuations;
        let origin = turn.origin;
        let options = self.lead_turn_options(session_id, &context, turn);
        let TurnContext {
            session,
            backend,
            log,
            hooks,
            cwd,
            ..
        } = context;

        // The hooks may refuse the input. It is not stored, no turn runs, and
        // a pending approval stays pending. A queued message was screened
        // when it was admitted.
        let submitted = if queued.is_some() {
            PromptSubmitResult::Pass
        } else {
            hooks
                .prompt_submit(&PromptSubmitCtx {
                    session_id: session_id.to_string(),
                    text: crate::hooks::prompt_text(&content),
                    mentions: crate::hooks::mention_paths(&content),
                    origin,
                })
                .await
        };
        if let PromptSubmitResult::Block { reason } = submitted {
            tracing::info!(session_id, reason = %reason, "a hook blocked the prompt");
            // The clients are told as they are of any input the daemon
            // refuses, so a headless run fails with the reason. A wake is no
            // one's prompt, so it blocks quietly.
            if origin != TurnOrigin::Wake {
                let _ = sink.send(ServerEvent::Error {
                    message: format!("The prompt was blocked by a hook: {reason}"),
                    code: None,
                });
            }
            return Ok(None);
        }

        // A new message supersedes an approval the user never answered.
        // Drop the pending batch so a late answer cannot run its calls
        // after the fact. The loop answers those calls as interrupted
        // before its first provider request, which keeps the transcript
        // valid.
        if self.void_pending_approvals(session_id).await > 0 {
            tracing::info!(session_id, "new message superseded a pending approval");
        }

        // Append the user message and persist before kicking off the turn.
        let mut snapshot_key = None;
        {
            let mut sess = session.lock().await;
            let mut user_message = TranscriptMessage::new(Role::User, content);
            if let Some(item) = &queued {
                user_message.id = item.message_id.clone();
            }
            if let Some(text) =
                owner_text.or_else(|| queued.as_ref().and_then(|item| item.owner_text.clone()))
            {
                sess.owner_inputs.push(rb_schema::session::OwnerInput {
                    message_id: user_message.id.clone(),
                    text,
                });
            }
            // What this turn runs under, so a rewind to before a later turn
            // can put the model, effort and mode back.
            if rb_agent::session::rewind::is_user_turn(&user_message) {
                rb_agent::session::rewind::note_turn_settings(
                    &mut sess,
                    &user_message.id,
                    &settings.0,
                    &settings.1,
                    &settings.2,
                );
                // The snapshot a rewind to this turn restores is taken now,
                // before the turn can change a file.
                snapshot_key = Some(user_message.id.clone());
            }
            sess.messages.push(user_message.clone());
            sess.touch();
            log.save(&sess).await?;
            let _ = sink.send(ServerEvent::MessageAdded {
                message: user_message.clone(),
            });
            rb_agent::hooks::notify_added(hooks.as_ref(), &sess, &user_message).await;
            // The transcript holds it now: it is no longer waiting.
            if let Some(item) = queued {
                self.deliver_queued(session_id, &item, &sink, true).await;
            }
        }

        // The workspace as it stands before the turn's first tool call.
        // Runs before the turn starts and holds no lock, so a slow `git
        // add` delays only this turn's first request.
        if let Some(key) = snapshot_key {
            let config = self.snapshot_config(session_id).await;
            self.snapshot_workspace(session_id, &cwd, &config, Some(&key))
                .await;
        }

        // Top-level sessions can spawn — that's how a lead agent
        // creates a team. Per-agent narrowing happens in spawn_child
        // when a child runs its own turn.
        let outcome = backend
            .run(
                &setup,
                &mut *session.lock().await,
                log.as_ref(),
                sink.into(),
                TurnInput::Continue,
                options,
            )
            .await?;
        Ok(self.record_turn_outcome(session_id, outcome).await)
    }

    /// Broadcast `TurnReady` for a turn that has ended, unless it only
    /// paused for a tool approval. A client submits its queued input on
    /// `TurnReady`; sent during a pause, that message would take the place
    /// of the approval and void the calls the user was about to decide on.
    /// The approval continuation announces `TurnReady` when it ends.
    pub async fn announce_turn_ready(&self, bus: &SessionBus, session_id: &str) {
        if self.session_awaiting_approval(session_id).await {
            return;
        }
        self.finish_turn_in(bus, session_id, None).await;
        self.send_turn_ready(bus, session_id, None);
    }

    /// End the turn `turn_id` in the session's stream with its result, built
    /// from the events the turn sent. The turn runner calls it while the turn
    /// still holds the session's slot, so no other turn's events can come
    /// between the turn's last event and its result.
    pub(crate) async fn finish_turn_in(
        &self,
        bus: &SessionBus,
        session_id: &str,
        turn_id: Option<&str>,
    ) -> rb_ipc::stream::TurnResult {
        let slot = self.providers.selection(session_id).await;
        bus.finish_turn(
            &rb_ipc::stream::TurnFacts {
                session_id,
                provider: &slot.name,
                model: &slot.model,
            },
            turn_id,
        )
    }

    /// Say the session is idle: the turn `turn_id` is over and its result
    /// has been sent.
    pub(crate) fn send_turn_ready(
        &self,
        bus: &SessionBus,
        session_id: &str,
        turn_id: Option<&str>,
    ) {
        let event = ServerEvent::TurnReady {
            session_id: session_id.to_string(),
        };
        match turn_id {
            Some(turn_id) => bus.send_in_turn(event, turn_id),
            None => bus.send(event),
        }
    }

    /// Apply the options of a client with no person at the other end. See
    /// [`ClientRequest::SetRunOptions`]. The last event of the answer is
    /// `RunOptionsSet`.
    #[allow(clippy::too_many_arguments)]
    pub async fn set_run_options(
        &self,
        session_id: &str,
        append_system_prompt: Option<String>,
        max_turns: Option<u32>,
        on_ask: Option<AskAction>,
        agent: Option<String>,
        permission_mode: Option<String>,
        child: bool,
    ) -> Result<Vec<ServerEvent>> {
        let _operation = self.admit_operation()?;
        let runtime = self
            .get_runtime(session_id)
            .await
            .ok_or_else(|| anyhow!("unknown session"))?;
        if max_turns == Some(0) {
            return Err(anyhow!("max_turns must be at least 1"));
        }
        if child && agent.is_none() {
            return Err(anyhow!("a child's prompt is an agent's: name the agent"));
        }
        // Everything is checked first, so a refusal leaves the session as it
        // was.
        // A session that was not unlocked has no such mode to find, so the
        // shipped one is named as well: the message is the same either way.
        if let Some(mode) = &permission_mode
            && (runtime.engine.mode_is_launch_only(mode)
                || mode == rb_tools::permissions::registry::DANGEROUS_MODE)
        {
            return Err(Refusal::new(
                rb_ipc::ErrorCode::UnknownPermissionMode,
                format!(
                    "permission mode {mode} starts only with a launch: use --dangerous, not \
                     --permission-mode"
                ),
            )
            .into());
        }
        if let Some(mode) = &permission_mode
            && !runtime.engine.has_mode(mode)
        {
            return Err(Refusal::new(
                rb_ipc::ErrorCode::UnknownPermissionMode,
                format!("unknown permission mode: {mode}"),
            )
            .into());
        }
        if let Some(mode) = &permission_mode {
            crate::modes::reviewer_named(&runtime, mode)?;
        }
        let agent = match agent {
            Some(name) => {
                let definition = {
                    let registry = runtime.host.agents_registry();
                    let registry = registry.lock().unwrap_or_else(|e| e.into_inner());
                    registry.get_agent(&name).cloned().ok_or_else(|| {
                        Refusal::new(
                            rb_ipc::ErrorCode::UnknownAgent,
                            format!(
                                "unknown agent {name}. Known: {}",
                                registry.agent_names().join(", ")
                            ),
                        )
                    })?
                };
                if !runtime.system_prompt.can_take_agent() {
                    return Err(anyhow!(
                        "the system prompt is already in use by this session and cannot take \
                         an agent"
                    ));
                }
                // An agent's mode is a startup request as well: only the
                // launch itself starts a launch-only mode.
                if let Some(mode) = &definition.permission.mode
                    && !runtime.plugins.run.dangerous
                    && (runtime.engine.mode_is_launch_only(mode)
                        || mode == rb_tools::permissions::registry::DANGEROUS_MODE)
                {
                    return Err(Refusal::new(
                        rb_ipc::ErrorCode::UnknownPermissionMode,
                        format!(
                            "agent {name} starts in permission mode {mode}, which starts only \
                             with a launch: use --dangerous"
                        ),
                    )
                    .into());
                }
                if let Some(mode) = &definition.permission.mode
                    && !runtime.engine.has_mode(mode)
                {
                    return Err(Refusal::new(
                        rb_ipc::ErrorCode::UnknownPermissionMode,
                        format!(
                            "agent {name} starts in permission mode {mode}, which is not defined"
                        ),
                    )
                    .into());
                }
                if let Some(mode) = &definition.permission.mode
                    && !runtime.plugins.run.dangerous
                {
                    crate::modes::reviewer_named(&runtime, mode)?;
                }
                Some(definition)
            }
            None => None,
        };
        if let Some(text) = append_system_prompt
            && !runtime.system_prompt.set_append(text)
        {
            return Err(anyhow!(
                "the system prompt is already in use by this session and cannot take additions"
            ));
        }
        // Absent leaves the session as it is: a resumed child stays one.
        if child
            && !runtime
                .system_prompt
                .set_shape(rb_schema::prompt::Shape::Child)
        {
            return Err(anyhow!(
                "the system prompt is already in use by this session and cannot change its shape"
            ));
        }
        if max_turns.is_some() {
            runtime.update_turn_limits(|limits| limits.max_turns = max_turns);
        }
        // A client that answers approvals by policy has nobody to ask: the
        // session's questions take their defaults, now and from now on.
        if on_ask.is_some() {
            self.set_questions_headless(session_id, true);
        }
        match on_ask {
            Some(AskAction::Deny) => runtime.set_ask_policy(AskPolicy::Deny),
            Some(AskAction::Allow) => runtime.set_ask_policy(AskPolicy::Allow),
            None => {}
        }
        let mut events = Vec::new();
        if let Some(definition) = agent {
            // The agent's mode is where the session starts. A client that
            // wants another sets it after.
            // A launch that asked for `dangerous` keeps it: the agent's mode
            // is the default of a launch that named none.
            if let Some(mode) = definition
                .permission
                .mode
                .clone()
                .filter(|_| !runtime.plugins.run.dangerous)
            {
                let mode_stamp = self.apply_startup_mode(session_id, mode.clone()).await?;
                events.push(ServerEvent::PermissionModeChanged {
                    mode,
                    session_id: Some(session_id.to_string()),
                    mode_stamp: Some(mode_stamp),
                });
            }
            runtime.system_prompt.take_agent(&definition.name);
            runtime.set_lead_agent(definition);
        }
        if let Some(mode) = permission_mode {
            events.extend(self.set_permission_mode(session_id, mode).await?);
        }
        // Everything that shapes the prompt is set: assemble it now, so the
        // run's `init` event can say what it holds.
        self.ensure_prompt(session_id).await?;
        events.push(ServerEvent::RunOptionsSet {
            session_id: session_id.to_string(),
        });
        Ok(events)
    }
}
