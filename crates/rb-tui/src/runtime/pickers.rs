use super::*;

/// What a switch away from the session on show waits for.
#[derive(Debug, Default)]
pub(crate) struct LeaveState {
    /// The switch the user is asked to confirm.
    pub(crate) pending: Option<PendingLeave>,
}

/// A switch waiting for the user's yes.
#[derive(Debug)]
pub(crate) struct PendingLeave {
    /// The session it leaves.
    session_id: String,
    then: LeaveThen,
    /// What the question named as stopping.
    work: rb_ipc::SessionWork,
    /// The turn that runs ends of its own and does not hold the switch.
    turn_ends: bool,
}

/// Where a switch goes once the session on show may be left.
#[derive(Debug)]
pub(crate) enum LeaveThen {
    /// `/new`.
    New,
    /// A saved session picked to resume.
    Resume(String, Option<String>),
    /// The copy a fork made, with the prompt it puts back in the input.
    Fork {
        session_id: String,
        prompt: Option<String>,
        images: Vec<rb_schema::transcript::ImageRef>,
    },
    /// The fresh session a plan was approved for, and its first message.
    Plan { session_id: String, prompt: String },
    /// Another live session tree, and the child to open in it.
    Attach {
        session_id: String,
        focus: Option<String>,
    },
}

/// What the daemon says leaving the session on show would end. Nothing when
/// another client holds it too.
#[derive(Default)]
struct Leaving {
    /// Its turn, which a switch never stops.
    turn: bool,
    /// Work besides a turn, which the user is asked about.
    work: rb_ipc::SessionWork,
}

impl TuiRuntime {
    /// Whether the view may leave the session on show for `then` now. A
    /// session lives while a client holds it, so leaving one this client is
    /// the last to hold ends it. A running turn refuses the switch: the
    /// user waits for it or cancels it first. Other work running for it asks
    /// first, and a yes runs `then` (`session.leave`). Nothing else waits.
    /// `turn_ends`: the turn that runs is ending of its own (a plan approved
    /// for a fresh session), and does not hold the switch.
    pub(crate) async fn may_leave(&mut self, then: LeaveThen, turn_ends: bool) -> Result<bool> {
        let Some(current) = self.snapshot.session_id.clone() else {
            return Ok(true);
        };
        let Leaving { turn, work } = self.leaving(&current).await?;
        if turn && !turn_ends {
            self.refuse_leaving_a_turn();
            return Ok(false);
        }
        if work.is_idle() {
            return Ok(true);
        }
        self.ask_to_leave(PendingLeave {
            session_id: current,
            then,
            work,
            turn_ends,
        })
        .await?;
        Ok(false)
    }

    fn refuse_leaving_a_turn(&mut self) {
        self.warning(
            "A turn is running in this session, and leaving it would end it: no other \
             client holds it. Wait for the turn or cancel it (Esc) first.",
        );
    }

    /// Ask the user whether to leave, naming what stops: `rb.ui.session_leave`
    /// answers with `session.leave` or `session.stay`.
    async fn ask_to_leave(&mut self, pending: PendingLeave) -> Result<()> {
        self.before_lua();
        let ctx = serde_json::json!({
            "session_id": pending.session_id,
            "work": pending.work,
        });
        self.leave.pending = Some(pending);
        match self.lua.call_module("rb.ui.session_leave", "confirm", ctx) {
            Ok(result) => {
                self.sync_effects();
                // A replacement may answer at once instead of asking.
                if !matches!(result, CommandResult::None) {
                    let (_, action) = Box::pin(self.apply_command_result(result)).await?;
                    if let Some(action) = action {
                        Box::pin(self.dispatch_action(action)).await?;
                    }
                }
            }
            Err(error) => {
                self.leave.pending = None;
                self.failure(format!("Could not ask before leaving the session: {error}"));
            }
        }
        Ok(())
    }

    /// Ask the daemon what leaving `session_id` would end.
    async fn leaving(&mut self, session_id: &str) -> Result<Leaving> {
        let reply = self
            .client
            .request(ClientRequest::GetSessionStatus {
                session_id: session_id.to_string(),
            })
            .await?;
        let status = reply.into_iter().find_map(|event| match event {
            ServerEvent::SessionStatus {
                live,
                clients,
                turn,
                work,
                ..
            } => Some((live, clients, turn, work)),
            _ => None,
        });
        Ok(match status {
            // This client is one of the holders: with more, another one
            // holds it too.
            Some((true, clients, turn, work)) if clients <= 1 => Leaving { turn, work },
            _ => Leaving::default(),
        })
    }

    /// The user said yes to leaving the session: go where the switch was
    /// going. Nothing when the view moved on meanwhile.
    /// What runs may have changed while the question was up, so the daemon
    /// is asked again: a turn that started refuses the switch, and work past
    /// what the question named asks again.
    pub(crate) async fn leave_confirmed(&mut self) -> Result<()> {
        let Some(pending) = self.leave.pending.take() else {
            return Ok(());
        };
        if self.snapshot.session_id.as_deref() != Some(pending.session_id.as_str()) {
            return Ok(());
        }
        let Leaving { turn, work } = self.leaving(&pending.session_id).await?;
        if turn && !pending.turn_ends {
            self.refuse_leaving_a_turn();
            return Ok(());
        }
        if !within(&work, &pending.work) {
            return self.ask_to_leave(PendingLeave { work, ..pending }).await;
        }
        self.leave_for(pending.then).await
    }

    /// The user said no: the view stays, and the switch is forgotten.
    pub(crate) fn leave_declined(&mut self) {
        self.leave.pending = None;
    }

    async fn leave_for(&mut self, then: LeaveThen) -> Result<()> {
        match then {
            LeaveThen::New => self.open_new_session_now().await,
            LeaveThen::Resume(session_id, message) => self.resume_now(session_id, message).await,
            LeaveThen::Fork {
                session_id,
                prompt,
                images,
            } => self.open_fork(session_id, prompt, images).await,
            LeaveThen::Plan { session_id, prompt } => {
                if self.switch_session(session_id, false).await? {
                    self.handle_user_input(prompt).await?;
                }
                Ok(())
            }
            LeaveThen::Attach { session_id, focus } => {
                self.attach_now(session_id, focus).await?;
                Ok(())
            }
        }
    }

    /// Open the view of the child `child` of the session on show, or take
    /// the view back to the session (`None`). A view inside this client's
    /// attachment: it leaves nothing, so nothing guards it.
    pub(crate) async fn focus_child(&mut self, child: Option<String>) -> Result<()> {
        self.leave_child_observation().await?;
        if let Some(child) = child
            && self.snapshot.session_id.is_some()
        {
            if self.snapshot.runs.by_id.contains_key(&child) {
                self.begin_child_observation(child).await?;
            } else {
                self.warning("That agent is not in this session's tree.");
            }
        }
        Ok(())
    }

    /// Attach this client to the live tree `target` names: a top-level
    /// session, or a child agent, which opens its parent's tree with the
    /// child's view. Leaving the session on show is guarded as a resume is.
    /// A child of the tree already on show is a view, not a switch.
    pub(crate) async fn attach_session(&mut self, target: String) -> Result<()> {
        let current = self.snapshot.session_id.clone();
        if current.as_deref() == Some(target.as_str()) {
            return self.focus_child(None).await;
        }
        if self.snapshot.runs.by_id.contains_key(&target) {
            return self.focus_child(Some(target)).await;
        }
        let reply = self
            .client
            .request(ClientRequest::ResolveSession {
                session_id: target.clone(),
            })
            .await?;
        let mut resolved = None;
        for event in reply {
            match event {
                ServerEvent::SessionResolved { root, child, .. } => resolved = Some((root, child)),
                ServerEvent::Error { message, .. } => {
                    self.failure(format!("Cannot attach to {target}: {message}"));
                    return Ok(());
                }
                _ => {}
            }
        }
        let Some((root, focus)) = resolved else {
            self.failure(format!(
                "Cannot attach to {target}: the daemon did not say."
            ));
            return Ok(());
        };
        if current.as_deref() == Some(root.as_str()) {
            return self.focus_child(focus).await;
        }
        if !self
            .may_leave(
                LeaveThen::Attach {
                    session_id: root.clone(),
                    focus: focus.clone(),
                },
                false,
            )
            .await?
        {
            return Ok(());
        }
        self.attach_now(root, focus).await?;
        Ok(())
    }

    /// Attach to the live session `session_id`, leave the one on show, and
    /// open the view of `focus` in the new one. A refusal stays a notice and
    /// the view keeps its session. Whether it attached.
    pub(crate) async fn attach_now(
        &mut self,
        session_id: String,
        focus: Option<String>,
    ) -> Result<bool> {
        let previous = self.snapshot.session_id.clone();
        self.mode_list_requested = None;
        let mut pending = self
            .client
            .request_later(ClientRequest::AttachSession {
                session_id: session_id.clone(),
            })
            .await?;
        // Whatever else the daemon says meanwhile (the session on show goes
        // on, and may tell this client it was detached) is handled as it is
        // at any time. Only the answer to this request ends the wait.
        let reply = loop {
            tokio::select! {
                reply = &mut pending => {
                    break reply.map_err(|_| anyhow!("daemon disconnected during attach"))?;
                }
                event = self.client.next_event() => match event {
                    Some(event @ ServerEvent::InputRejected { .. }) => {
                        self.record_submission_event(&event);
                    }
                    Some(event) => Box::pin(self.handle_server_event(event)).await?,
                    None => return Err(anyhow!("daemon disconnected during attach")),
                },
            }
        };
        let mut accepted = None;
        let mut rest = Vec::new();
        for event in reply {
            match event {
                ServerEvent::AttachAccepted { .. } if accepted.is_none() => accepted = Some(event),
                ServerEvent::AttachRejected { reason, .. }
                | ServerEvent::Error {
                    message: reason, ..
                } => {
                    self.restore_rejected_submissions();
                    self.failure(format!("Cannot attach to {session_id}: {reason}"));
                    return Ok(false);
                }
                other => rest.push(other),
            }
        }
        let Some(accepted) = accepted else {
            self.restore_rejected_submissions();
            self.failure(format!(
                "Cannot attach to {session_id}: the daemon did not accept it."
            ));
            return Ok(false);
        };
        let _ = reduce_server_event(&mut self.snapshot, &mut self.diagnostics, accepted);
        // A detach of the session just left, heard while the attach waited,
        // is no reason to leave the one now on show.
        if self
            .status
            .detached
            .as_ref()
            .is_some_and(|(from, _)| Some(from) == previous.as_ref())
        {
            self.status.detached = None;
        }
        self.complete_switch(previous, true).await?;
        // The rest of the answer is the new session's, and starts from the
        // view the accepted attach made.
        for event in rest {
            Box::pin(self.handle_server_event(event)).await?;
        }
        if let Some(child) = focus {
            self.begin_child_observation(child).await?;
        }
        Ok(true)
    }

    /// Stop watching `previous` after the client moved to another session.
    /// A session lives while a client holds it: when this client was the last
    /// one, the session ends with the detach, and what ran for it stops.
    pub(crate) async fn leave_session(&mut self, previous: Option<String>) -> Result<()> {
        if let Some(session_id) = previous {
            self.client
                .send(ClientRequest::DetachSession { session_id })
                .await?;
        }
        Ok(())
    }

    /// What follows a switch to a session the daemon opened, however the
    /// switch was noticed: the old session detaches, and the view starts clean
    /// for the new one. `switched` is false when the session on show was
    /// resumed again, which keeps its queue.
    pub(crate) async fn complete_switch(
        &mut self,
        previous: Option<String>,
        switched: bool,
    ) -> Result<()> {
        self.surface.abandoned_open = None;
        self.lua_ui.earlier.reset();
        // A watch and its parked draft belonged to the old view. Do not
        // restore them over the new session's input.
        self.surface.parent_draft = None;
        self.leave_child_observation().await?;
        self.leave_session(previous).await?;
        if switched {
            self.surface.child_histories.clear();
            self.surface.input.history = Default::default();
            self.surface
                .input
                .history
                .load_from_transcript(&self.snapshot.transcript.messages);
            // A late reply cannot carry the old conversation's draft here.
            self.history_refused();
            // The launch's unlock covered the session left, not this one.
            self.unlock = false;
            self.launch_wait = LaunchWait::None;
            // A submit in the session we left cannot keep this one busy.
            self.surface.waiting_since = None;
            self.snapshot.transcript.streaming.waiting = false;
            self.surface.parent_approval_ids.clear();
            self.surface.staged_approvals.clear();
        }
        self.sync_ui_plugins()?;
        if switched {
            self.return_queue_to_input();
        } else {
            self.surface.input.text.clear();
            self.surface.input.cursor = 0;
            self.surface.attachments.clear();
        }
        self.retry_pending_submissions().await;
        self.surface.scroll_offsets.clear();
        self.surface.modal_stack.clear();
        // The pickers go, and their ids go with them: the callbacks they
        // parked stay in the VM the switch keeps, so a fixed id ("model",
        // "file") that stayed parked would refuse every later open.
        for picker in &self.lua_ui.overlays {
            self.lua.forget_overlay(&picker.spec.id);
        }
        self.lua_ui.overlays.clear();
        self.render_cache = PanelRenderCache::new();
        if switched {
            self.surface.mode = "insert".to_string();
        }
        Ok(())
    }

    /// Open a fresh session without restarting the process, once the
    /// session on show may be left.
    pub(crate) async fn open_new_session(&mut self) -> Result<()> {
        if self.new_session_model().is_none() {
            self.warning("No model is selected yet. Pick one with /model, then run /new.");
            return Ok(());
        }
        if !self.may_leave(LeaveThen::New, false).await? {
            return Ok(());
        }
        self.open_new_session_now().await
    }

    /// The provider and model a new session starts on: the ones this one runs
    /// on. With none known there is nothing to keep, and a guess would start
    /// the session on a provider the user may not have.
    fn new_session_model(&self) -> Option<(String, String)> {
        Some((
            self.snapshot.provider.current.clone()?,
            self.snapshot.model.current.clone()?,
        ))
    }

    async fn open_new_session_now(&mut self) -> Result<()> {
        let Some((provider, model)) = self.new_session_model() else {
            self.warning("No model is selected yet. Pick one with /model, then run /new.");
            return Ok(());
        };
        let cwd = self.snapshot.working_dir.clone().unwrap_or_else(|| {
            std::env::current_dir()
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_else(|_| ".".to_string())
        });

        let previous = self.snapshot.session_id.clone();
        self.mode_list_requested = None;
        // A new session is not what `--resume --dangerous` was for.
        self.launch_wait = LaunchWait::None;
        self.client
            .send(ClientRequest::OpenSession {
                resume: None,
                provider,
                model,
                cwd,
                add_dirs: Vec::new(),
                plugin_dirs: self.plugin_dirs.clone(),
                trust_workspace: false,
                grants: Vec::new(),
                session_id: None,
                selection_override: None,
                self_dev: false,
                dangerous: false,
                unlock: false,
            })
            .await?;

        // Wait for the new session's SessionOpened. The view already shows a
        // session, so an event of that one (a `TurnReady`, say) must not end
        // the wait: only an open with another id does. An `Error` ends it too,
        // the daemon having refused the open. An error has no request id, so
        // it may be another's: `abandoned_open` makes the real
        // `SessionOpened`, if it comes, detach the session this one left.
        loop {
            let Some(event) = self.client.next_event().await else {
                return Err(anyhow!("daemon disconnected during new session"));
            };
            let done = match &event {
                ServerEvent::SessionOpened { session_id, .. } => {
                    (Some(session_id) != previous.as_ref()).then_some(true)
                }
                ServerEvent::Error { .. } => Some(false),
                _ => None,
            };
            if !self.record_submission_event(&event) {
                let _ = reduce_server_event(&mut self.snapshot, &mut self.diagnostics, event);
            }
            match done {
                Some(true) => break,
                Some(false) => {
                    self.surface.waiting_since = None;
                    self.surface.abandoned_open = previous;
                    self.restore_rejected_submissions();
                    return Ok(());
                }
                None => {}
            }
        }
        self.complete_switch(previous, true).await?;

        Ok(())
    }

    /// Open the saved session `session_id` in this client, leaving the one
    /// shown once it may be left. A refusal stays in the transcript and the
    /// view keeps its session. The session on show, picked again, is opened
    /// again in place.
    pub(crate) async fn resume_session(&mut self, session_id: String) -> Result<LoopControl> {
        self.resume_at(session_id, None).await
    }

    pub(super) async fn resume_at(
        &mut self,
        session_id: String,
        message: Option<String>,
    ) -> Result<LoopControl> {
        let same = self.snapshot.session_id.as_deref() == Some(session_id.as_str());
        if same && let Some(id) = message {
            // Already in this transcript. Keep unsent input and loaded pages.
            self.focus_saved_message(id);
            return Ok(LoopControl::Continue);
        }
        if !same
            && !self
                .may_leave(
                    LeaveThen::Resume(session_id.clone(), message.clone()),
                    false,
                )
                .await?
        {
            return Ok(LoopControl::Continue);
        }
        self.resume_now(session_id, message).await?;
        Ok(LoopControl::Continue)
    }

    async fn resume_now(&mut self, session_id: String, message: Option<String>) -> Result<()> {
        // Only a session picked from the startup picker is the launch's.
        let launch = std::mem::take(&mut self.launch_wait) == LaunchWait::Picked;
        if self.switch_session(session_id, launch).await?
            && let Some(id) = message
        {
            self.focus_saved_message(id);
        }
        Ok(())
    }

    /// Open the copy a fork made, with the prompt of the turn it was cut
    /// at back in the input.
    pub(crate) async fn open_fork(
        &mut self,
        session_id: String,
        prompt: Option<String>,
        images: Vec<rb_schema::transcript::ImageRef>,
    ) -> Result<()> {
        // The prompt stays with the user when the copy does not open.
        if !self.switch_session(session_id, false).await? {
            return Ok(());
        }
        if let Some(prompt) = prompt {
            let prompt = self.restore_message(&prompt, &images);
            // Messages that came back from the old session's queue stay
            // below the prompt of the turn.
            let kept = std::mem::take(&mut self.surface.input.text);
            self.surface.input.text = if kept.is_empty() {
                prompt
            } else {
                format!("{prompt}\n{kept}")
            };
            self.surface.input.cursor = self.surface.input.text.len();
        }
        Ok(())
    }

    /// [`resume_session`](Self::resume_session), and whether the session
    /// opened. Waits for `SessionOpened`, which resets the view, or for the
    /// daemon's refusal. A caller that goes on in the new session, such as a
    /// plan handoff, checks the answer.
    pub(crate) async fn switch_session(
        &mut self,
        session_id: String,
        launch: bool,
    ) -> Result<bool> {
        let provider = self
            .snapshot
            .provider
            .current
            .clone()
            .unwrap_or_else(|| "anthropic".to_string());
        let model = self
            .snapshot
            .model
            .current
            .clone()
            .unwrap_or_else(|| "claude-sonnet-4-5".to_string());
        let cwd = self.snapshot.working_dir.clone().unwrap_or_else(|| {
            std::env::current_dir()
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_else(|_| ".".to_string())
        });

        // Resuming the session already shown keeps its attachment.
        let previous = self
            .snapshot
            .session_id
            .clone()
            .filter(|current| *current != session_id);
        self.mode_list_requested = None;
        // `launch`: the session was picked from the startup picker of
        // `--resume --dangerous`, so it starts in the mode.
        // Opening the session on screen again is the same launch.
        let same_session = self.snapshot.session_id.as_deref() == Some(session_id.as_str());
        self.client
            .send(ClientRequest::OpenSession {
                resume: Some(session_id.clone()),
                provider,
                model,
                cwd,
                add_dirs: Vec::new(),
                plugin_dirs: self.plugin_dirs.clone(),
                trust_workspace: false,
                grants: Vec::new(),
                session_id: None,
                selection_override: None,
                self_dev: false,
                dangerous: launch,
                unlock: self.unlock && same_session,
            })
            .await?;

        // The view already shows a session, so an event of it, such as the
        // `TurnReady` that ends the turn which started this switch, must not
        // end the wait. The daemon answers a failed open with an `Error` and
        // nothing else, so that ends it too.
        let opened = loop {
            let Some(event) = self.client.next_event().await else {
                return Err(anyhow!("daemon disconnected during session resume"));
            };
            let done = match &event {
                ServerEvent::SessionOpened { session_id: id, .. } => {
                    (*id == session_id).then_some(true)
                }
                ServerEvent::Error { .. } => Some(false),
                _ => None,
            };
            if !self.record_submission_event(&event) {
                let _ = reduce_server_event(&mut self.snapshot, &mut self.diagnostics, event);
            }
            if let Some(opened) = done {
                break opened;
            }
        };
        if !opened {
            self.surface.waiting_since = None;
            self.surface.abandoned_open = previous;
            self.restore_rejected_submissions();
            return Ok(false);
        }
        let switched = previous.is_some();
        self.complete_switch(previous, switched).await?;
        if launch {
            self.unlock = true;
        }

        Ok(true)
    }
}

/// Whether `now` runs no more of anything than `named`.
fn within(now: &rb_ipc::SessionWork, named: &rb_ipc::SessionWork) -> bool {
    now.agents <= named.agents
        && now.monitors <= named.monitors
        && now.jobs <= named.jobs
        && now.teams <= named.teams
}
