use super::*;
use rb_ipc::CompactionTrigger;

impl TuiRuntime {
    pub(crate) async fn handle_server_event(&mut self, event: ServerEvent) -> Result<()> {
        // A reload is the moment the files are likely to have changed.
        let reloaded = matches!(&event, ServerEvent::PermissionsReloaded { session_id, .. }
            if self.snapshot.session_id.as_ref() == Some(session_id));
        let viewed_was_running = self.snapshot.viewed_child_running();
        if let Some(playback) = &mut self.playback {
            playback.observe(&self.snapshot, &event);
        }
        let result = self.handle_server_event_inner(event).await;
        // A refused or ended watch clears the view: the main session's draft
        // is the input again before any key, paste or script reaches it.
        if self.snapshot.observation.is_none() {
            self.restore_parent_draft();
        }
        // The child on screen started another run: the view follows it.
        if result.is_ok() && !viewed_was_running && self.snapshot.viewed_child_running() {
            self.follow_resumed_child().await?;
        }
        if reloaded && result.is_ok() {
            self.config_reloaded();
        }
        result
    }

    /// Record the decision even while waiting for another session to open.
    /// The caller restores rejected input once it knows which composer stays.
    /// Admissions and deliveries still go through the normal event reducer.
    pub(super) fn record_submission_event(&mut self, event: &ServerEvent) -> bool {
        match event {
            ServerEvent::InputRejected {
                session_id,
                client_msg_id,
                message,
            } => {
                self.submission_rejected(session_id, client_msg_id);
                self.failure(format!("Message rejected in {session_id}: {message}. Draft and images kept for that session."));
                return true;
            }
            ServerEvent::InputAdmissionUncertain {
                session_id,
                message,
                ..
            } => {
                self.warning(format!("Admission unconfirmed in {session_id}: {message}. Message and images retained; retry uses the same id."));
                return true;
            }
            ServerEvent::InputAdmitted {
                session_id,
                client_msg_id,
                ..
            }
            | ServerEvent::InputDelivered {
                session_id,
                client_msg_id,
                ..
            } => self.submission_acknowledged(session_id, client_msg_id),
            _ => {}
        }
        false
    }

    async fn handle_server_event_inner(&mut self, event: ServerEvent) -> Result<()> {
        if self.status.attach_failed {
            return Ok(());
        }
        // An `Error` ended a `/new` or a resume that the daemon did go on to
        // make: the view moves to the new session, so the old one detaches.
        if let ServerEvent::SessionOpened { session_id, .. } = &event
            && let Some(left) = self.surface.abandoned_open.take()
            && left != *session_id
        {
            reduce_server_event(&mut self.snapshot, &mut self.diagnostics, event)?;
            return self.complete_switch(Some(left), true).await;
        }
        if let Some(target) = self.status.attaching.as_ref() {
            match &event {
                ServerEvent::AttachRejected { session_id, reason } if session_id == target => {
                    self.fail_attach(format!("attach failed: {reason}"));
                    return Ok(());
                }
                ServerEvent::Subscribed { session_id, .. } if session_id == target => {
                    self.status.attaching = None;
                    self.snapshot.daemon.status.clear();
                    // The attach was given a child's id: its view opens in
                    // the tree it came to.
                    if let Some(child) = self.status.attach_focus.take() {
                        self.begin_child_observation(child).await?;
                    }
                }
                _ => {}
            }
        }
        if let ServerEvent::ChildObservationRejected {
            observer_id,
            reason,
            ..
        } = &event
            && self
                .snapshot
                .observation
                .as_ref()
                .is_some_and(|o| &o.observer_id == observer_id)
        {
            self.failure(format!("The agent's view could not open: {reason}"));
        }
        if self.record_submission_event(&event) {
            self.restore_rejected_submissions();
            return Ok(());
        }
        // Child control never attaches/resumes a session or overwrites the parent's
        // permission cache. Replies are bound to both the request and live roster.
        if let ServerEvent::PermissionModeList {
            modes,
            current,
            picker_id: Some(id),
            ..
        } = &event
            && let Some((child, pending)) = self.mode_list_requested.clone()
            && pending == *id
            && self.snapshot.session_id.as_ref() != Some(&child)
        {
            let live = self
                .snapshot
                .runs
                .by_id
                .get(&child)
                .is_some_and(|run| run["status"] == "running");
            self.mode_list_requested = None;
            if live {
                self.before_lua();
                let parent_mode = self
                    .snapshot
                    .permission
                    .current_mode
                    .as_deref()
                    .unwrap_or("unknown");
                let ctx = serde_json::json!({
                    "session_id": child, "args": [], "modes": modes, "current": current,
                    "title": format!("Child mode: {current} · Esc back to parent"),
                    "restriction": format!("Child {child}; parent mode {parent_mode}. Ancestor veto remains enforced"),
                });
                if let Err(error) = self.lua.call_command("cmd.mode", ctx) {
                    self.failure(format!("Child control failed: {error}"));
                }
                self.sync_effects();
            }
            return Ok(());
        }
        if let ServerEvent::PermissionModeChanged {
            session_id: Some(child),
            mode,
            ..
        } = &event
            && self.snapshot.session_id.as_ref() != Some(child)
            && self.snapshot.runs.by_id.contains_key(child)
        {
            self.notice(format!("Child {child}: daemon confirmed mode {mode}. Ancestor veto still applies; existing rule/hook/scope approvals remain explicit. If a pending request remains, decide it individually or cancel/reissue."));
            return Ok(());
        }
        // A tagged picker reply belongs only to its live request. In particular,
        // it must not update the new session's cache after a switch or reconnect.
        if let ServerEvent::PermissionModeList {
            picker_id: Some(id),
            ..
        } = &event
            && !self
                .mode_list_requested
                .as_ref()
                .is_some_and(|(session, pending)| {
                    pending == id && self.snapshot.session_id.as_ref() == Some(session)
                })
        {
            return Ok(());
        }
        // A daemon swap and the update check go to the UI's own events, so
        // the default component (and a user's replacement) renders them.
        match &event {
            ServerEvent::DaemonSwap { event: swap } => {
                self.fire_ui_event(swap.name(), || {
                    serde_json::to_value(swap).unwrap_or_default()
                });
            }
            ServerEvent::Update { event: update } => {
                self.fire_ui_event(update.name(), || {
                    serde_json::to_value(update).unwrap_or_default()
                });
            }
            // The connection drops next, on purpose: reconnect after a
            // moment, keeping the screen.
            ServerEvent::Restarting { .. } => self.status.expect_restart(),
            // Another client detached this one: the loop ends, and the
            // reason is printed once the terminal is back.
            ServerEvent::Detached { session_id, by }
                if self.snapshot.session_id.as_ref() == Some(session_id) =>
            {
                self.status.detached = Some((
                    session_id.clone(),
                    format!(
                        "rustbucket: detached from session {session_id} by {}",
                        by.describe()
                    ),
                ));
            }
            _ => {}
        }
        // Handlers of `server.event` hear all of them, and the turn learns
        // how it ends.
        self.fire_server_event(&event);
        self.note_turn_ending(&event);
        // Keep retries on the same cancellation/queue handoff idempotent.
        // TurnReady ends the cancelled turn, but a queued handoff may still be
        // in flight. Once it starts (or no message remains to start it), the
        // next Esc must be able to cancel a new turn with a fresh id.
        if matches!(&event, ServerEvent::TurnReady { .. }) {
            if self.snapshot.queue.is_empty() {
                self.interrupt_transition = None;
            } else if let Some((_, handoff)) = &mut self.interrupt_transition {
                *handoff = true;
            }
        } else if matches!(
            &event,
            ServerEvent::InputDelivered {
                starts_turn: true,
                ..
            } | ServerEvent::SessionOpened { .. }
                | ServerEvent::Error { .. }
        ) || (self
            .interrupt_transition
            .as_ref()
            .is_some_and(|(_, handoff)| *handoff)
            && (matches!(&event, ServerEvent::MessageAdded { message } if message.role == rb_ipc::Role::User)
                || matches!(&event, ServerEvent::AssistantMessageStart)
                || matches!(&event, ServerEvent::InputQueue { items, .. } if items.is_empty())))
        {
            self.interrupt_transition = None;
        }

        // Clear waiting_since on any content event. Also clear the snapshot
        // `streaming.waiting` flag so a stale spinner can't outlive the
        // pending turn — the reducer below handles most cases, but errors
        // leave streaming state untouched and we want defence in depth.
        match &event {
            ServerEvent::AssistantTextDelta { .. }
            | ServerEvent::AssistantThinkingDelta { .. }
            | ServerEvent::AssistantToolUseStart { .. }
            | ServerEvent::AssistantMessageFinished { .. }
            | ServerEvent::TurnReady { .. }
            | ServerEvent::TurnCancelled { .. }
            | ServerEvent::Error { .. }
            | ServerEvent::CompactionFinished {
                trigger: CompactionTrigger::Manual,
                ..
            }
            | ServerEvent::CompactionFailed {
                trigger: CompactionTrigger::Manual,
                ..
            } => {
                self.surface.waiting_since = None;
                self.snapshot.transcript.streaming.waiting = false;
            }
            // The command ended and no turn follows: nothing else will
            // clear the flags `execute_command` set when it sent it.
            ServerEvent::CommandDone { turn: false, .. } => {
                self.surface.waiting_since = None;
                self.snapshot.transcript.streaming.waiting = false;
                let status = &self.snapshot.daemon.status;
                if status.starts_with("running /") || status.starts_with("cancelling") {
                    self.snapshot.daemon.status = "ready".to_string();
                }
            }
            // `/compact` sends no message, so nothing armed the spinner yet.
            ServerEvent::CompactionStarted { .. } if self.surface.waiting_since.is_none() => {
                self.surface.waiting_since = Some(Instant::now());
            }
            // A goal continuation or scheduled check can start with notes
            // alone. Let Esc interrupt and queue slash commands even before
            // the provider sends its first byte.
            ServerEvent::MessageInjected { .. } if !self.is_agent_running() => {
                self.surface.waiting_since = Some(Instant::now());
                self.snapshot.transcript.streaming.waiting = true;
            }
            // The daemon started a turn with a message that waited, or that
            // another client sent: nothing here typed it, so the spinner is
            // armed by the news. Esc must cancel this turn, not enter
            // transcript navigation.
            ServerEvent::InputDelivered {
                session_id,
                starts_turn: true,
                ..
            } if self.snapshot.session_id.as_ref() == Some(session_id)
                && !self.is_agent_running() =>
            {
                self.surface.waiting_since = Some(Instant::now());
                self.snapshot.transcript.streaming.waiting = true;
            }
            _ => {}
        }

        // The answer to a `rb.ui.request`: it goes to the request's callback,
        // and the view has nothing to keep of it.
        if let ServerEvent::PluginReply {
            id, result, error, ..
        } = event
        {
            self.plugin_reply(id, result, error);
            return Ok(());
        }

        // The answer to a pull-back: the message is out of the queue, so it
        // goes back in the input box.
        if let ServerEvent::InputRemoved { item, .. } = &event {
            self.surface
                .pulling_back
                .retain(|id| *id != item.client_msg_id);
            self.restore_to_input(&item.text.clone(), &item.images.clone());
        }
        // The daemon's list is the whole truth: no pull-back is still out.
        if matches!(
            event,
            ServerEvent::InputQueue { .. } | ServerEvent::Error { .. }
        ) {
            self.surface.pulling_back.clear();
        }

        // A request Lua sent with `claim_error` is over when its reply
        // arrives, and the reply is the caller's: it stays out of the
        // transcript.
        if self.claimed_reply(&event) {
            return Ok(());
        }

        // The daemon refused the answer the card sent (another client owns
        // the session, or the form does not fit): the question still waits.
        if let ServerEvent::Error { message, .. } = &event {
            self.answer_refused(message);
        }
        if let ServerEvent::Question { question } = &event {
            self.question_announced(&question.id);
        }
        // A failure a `rb.ui.ipc.send(.., { claim_error = fn })` call asked
        // for goes to its function, not to the transcript.
        if let ServerEvent::Error { message, .. } = &event
            && self.claimed_error(message)
        {
            return Ok(());
        }

        // Register one `/<name>` command per command whenever the daemon sends
        // the roster (on session open, on reload and when asked). Only an
        // explicit `/skills` request prints the skills to the transcript; the
        // session-open push stays silent (otherwise every startup dumps a
        // "skills: none" line).
        if let ServerEvent::CommandList { commands, .. } = &event {
            self.register_daemon_commands(commands);
            if std::mem::take(&mut self.skills_list_requested) {
                self.print_skill_list(commands);
            }
            return Ok(());
        }

        // Dictation refine result: insert the cleaned text at the cursor and
        // return to idle. The daemon ran the cleanup through the existing
        // provider interface (no client-side LLM call).
        if let ServerEvent::DictationRefined { text } = &event {
            self.insert_dictation_text(text);
            self.dictation_pipeline = None;
            self.set_dictation_phase(crate::dictation::DictationPhase::Idle);
            return Ok(());
        }

        // A reply that crosses a session switch belongs to the old
        // composer. Never open its fork or consume the current draft.
        if let ServerEvent::SessionForked {
            source_session_id: source,
            ..
        }
        | ServerEvent::SessionRewound {
            session_id: source, ..
        }
        | ServerEvent::HistoryRefused {
            session_id: source, ..
        } = &event
            && self.snapshot.session_id.as_ref() != Some(source)
        {
            return Ok(());
        }
        if matches!(
            event,
            ServerEvent::HistoryRefused { .. } | ServerEvent::Error { .. }
        ) {
            self.history_refused();
        }
        // The copy a fork made opens here, and replaces the view.
        if let ServerEvent::SessionForked { session_id, .. } = &event
            && self.surface.turns.awaiting_fork
        {
            let session_id = session_id.clone();
            return self.finish_fork(session_id).await;
        }
        // A plan approved for a fresh session: the transcript says so. The
        // client that answered the card then opens the new session and sends
        // it the plan as its first message. The other clients of the session
        // only show the line.
        if let ServerEvent::PlanHandoff {
            source_session_id,
            session_id,
            prompt,
        } = &event
            && self.snapshot.session_id.as_deref() == Some(source_session_id.as_str())
        {
            let (session_id, prompt) = (session_id.clone(), prompt.clone());
            let follows = self.surface.turns.awaiting_plan_handoff.take().as_deref()
                == Some(source_session_id.as_str());
            reduce_server_event(&mut self.snapshot, &mut self.diagnostics, event)?;
            // The planning turn ends with the approval: it does not hold the
            // switch. Work still running for the session asks first.
            let then = super::pickers::LeaveThen::Plan {
                session_id: session_id.clone(),
                prompt: prompt.clone(),
            };
            if follows
                && self.may_leave(then, true).await?
                && self.switch_session(session_id, false).await?
            {
                self.handle_user_input(prompt).await?;
            }
            return Ok(());
        }
        // The planning turn ended without a handoff: none is coming.
        if matches!(
            event,
            ServerEvent::TurnReady { .. } | ServerEvent::Error { .. }
        ) {
            self.surface.turns.awaiting_plan_handoff = None;
        }
        // A server that came up or went away changes the prompts it offers,
        // and prompts are commands: ask for the roster again.
        if let ServerEvent::McpServerStatus { session_id, server } = &event
            && (server.state == rb_ipc::McpServerState::Ready || !server.prompts.is_empty())
        {
            self.client
                .send(ClientRequest::ListCommands {
                    session_id: session_id.clone(),
                })
                .await?;
        }
        // A server that came up with resources: fetch them for the `@`
        // picker.
        if let ServerEvent::McpServerStatus { session_id, server } = &event
            && server.state == rb_ipc::McpServerState::Ready
            && server.resource_count > 0
        {
            self.client
                .send(ClientRequest::ListMcpResources {
                    session_id: session_id.clone(),
                })
                .await?;
        }
        let is_rewound = matches!(event, ServerEvent::SessionRewound { .. });
        let is_page = matches!(event, ServerEvent::TranscriptPage { .. });

        let is_approval_requested = matches!(event, ServerEvent::BatchApprovalRequested { .. });
        let is_turn_ready = matches!(event, ServerEvent::TurnReady { .. });
        let mode_picker_id = match &event {
            ServerEvent::PermissionModeList { picker_id, .. } => *picker_id,
            _ => None,
        };
        // A full reload sends the active session's new plugin set, including
        // changes saved from /plugins. Never replace this UI with a global list.
        let reports_plugins = matches!(&event, ServerEvent::PluginList { session_id: Some(id), .. }
            if self.snapshot.session_id.as_ref() == Some(id))
            || matches!(
                event,
                ServerEvent::SessionOpened { .. }
                    | ServerEvent::AttachAccepted { .. }
                    | ServerEvent::Subscribed { .. }
            );
        let also = self.what_the_event_also_is(&event);
        // What the plugins sent their UI halves, which the view keeps and
        // `rb.ui.plugin_state` reads.
        let payload_change = match &event {
            ServerEvent::Plugin { plugin, name, .. } => {
                super::plugin_channel::PayloadChange::One(plugin.clone(), name.clone())
            }
            ServerEvent::Subscribed { .. }
            | ServerEvent::SessionOpened { .. }
            | ServerEvent::AttachAccepted { .. } => super::plugin_channel::PayloadChange::All,
            _ => super::plugin_channel::PayloadChange::None,
        };
        let previous_session = self.snapshot.session_id.clone();
        let parent_ids = match &event {
            ServerEvent::BatchApprovalRequested { items, .. }
                if items.iter().any(|i| !i.served) =>
            {
                Some(
                    items
                        .iter()
                        .filter(|i| !i.served)
                        .map(|i| i.approval_id.clone())
                        .collect::<Vec<_>>(),
                )
            }
            _ => None,
        };
        let cancelled_parent = matches!(&event, ServerEvent::TurnCancelled { session_id }
            if self.snapshot.session_id.as_deref() == Some(session_id.as_str()));
        let clear_staging = match &event {
            ServerEvent::TurnCancelled { session_id, .. } => {
                self.snapshot.session_id.as_deref() == Some(session_id.as_str())
            }
            ServerEvent::BatchApprovalResolved {
                session_id,
                approval_ids,
            } => {
                self.snapshot.session_id.as_deref() == Some(session_id.as_str())
                    && approval_ids
                        .iter()
                        .any(|id| self.surface.parent_approval_ids.contains(id))
            }
            _ => false,
        };
        if clear_staging {
            self.surface.parent_approval_ids.clear();
            self.surface.staged_approvals.clear();
        }
        if let Some(ids) = &parent_ids
            && *ids != self.surface.parent_approval_ids
        {
            self.surface.staged_approvals.clear();
            self.surface.parent_approval_ids = ids.clone();
        }
        let previous_approval = self
            .snapshot
            .approval
            .batch
            .first()
            .map(|item| item.approval_id.clone());
        // A transcript sent anew, or any subscription (a reconnect that
        // replayed the stream answers with one, and the request in flight
        // went with the old link), starts the asking about earlier messages
        // over.
        if matches!(
            &event,
            ServerEvent::SessionOpened { .. }
                | ServerEvent::AttachAccepted { .. }
                | ServerEvent::Subscribed { .. }
                | ServerEvent::SessionRewound { .. }
        ) {
            self.lua_ui.earlier.reset();
        }
        self.surface.recap.observe(&event, Instant::now());
        let earlier_before = self.snapshot.transcript.earlier;
        let displayed_before = self.snapshot.displayed_transcript().earlier;
        reduce_server_event(&mut self.snapshot, &mut self.diagnostics, event)?;
        // The prompts of a page of earlier messages are older than every
        // entry of the input history.
        if is_page && self.snapshot.transcript.earlier < earlier_before {
            let added = earlier_before - self.snapshot.transcript.earlier;
            self.surface
                .parent_draft
                .as_mut()
                .unwrap_or(&mut self.surface.input)
                .history
                .prepend_from_transcript(&self.snapshot.transcript.messages[..added]);
        }
        if is_page
            && let Some(added) =
                displayed_before.checked_sub(self.snapshot.displayed_transcript().earlier)
            && added > 0
        {
            self.keep_current_match(added);
        }
        if self.snapshot.session_id != previous_session {
            self.retry_pending_submissions().await;
            self.surface.parent_approval_ids.clear();
            self.surface.staged_approvals.clear();
            let session_id = self.snapshot.session_id.clone();
            self.snapshot
                .approval
                .batch
                .retain(|card| Some(card.session_id.as_str()) == session_id.as_deref());
        } else if cancelled_parent {
            self.snapshot.approval.batch.retain(|item| item.served);
        } else if parent_ids.is_some() {
            // A replay of the same batch must not bring answered cards back.
            self.snapshot.approval.batch.retain(|item| {
                !self
                    .surface
                    .staged_approvals
                    .contains_key(&item.approval_id)
            });
        }
        let approval_changed = previous_approval.as_deref()
            != self
                .snapshot
                .approval
                .batch
                .first()
                .map(|item| item.approval_id.as_str());
        if approval_changed || self.snapshot.session_id != previous_session {
            self.surface.approval_reviewable = None;
            self.clear_card_text();
            self.surface.approval_expanded = false;
            self.surface.approval_details = false;
            self.surface.approval_grant = Default::default();
            self.surface.scroll_offsets.remove("input");
        }
        // Before the handlers: one that reads `rb.ui.plugin_state` for the
        // payload that woke it must see that payload.
        match payload_change {
            super::plugin_channel::PayloadChange::One(plugin, name) => {
                self.sync_plugin_entry(&plugin, &name)
            }
            super::plugin_channel::PayloadChange::All => self.sync_plugin_state(),
            super::plugin_channel::PayloadChange::None => {}
        }
        if let Some(also) = also {
            self.fire_what_the_event_also_is(also);
        }
        // After them: this may build the UI's VM again, and the new one
        // takes the payloads from the view.
        if reports_plugins {
            self.sync_ui_plugins()?;
        }
        if self
            .mode_list_requested
            .as_ref()
            .is_some_and(|(session, id)| {
                Some(*id) == mode_picker_id && self.snapshot.session_id.as_ref() == Some(session)
            })
        {
            self.mode_list_requested = None;
            let ctx = serde_json::json!({
                "session_id": self.snapshot.session_id,
                "args": [],
                "modes": self.snapshot.permission.modes,
                "current": self.snapshot.permission.current_mode,
            });
            self.before_lua();
            if let Err(e) = self.lua.call_command("cmd.mode", ctx) {
                self.failure(format!("/mode failed: {e}"));
            }
            self.sync_effects();
        }
        if is_rewound {
            self.after_rewind();
        }

        // A batch can come up, or change, while the user types: its keys
        // wait for the keyboard to rest.
        if is_approval_requested || approval_changed {
            self.surface.approval_quiet =
                crate::state::KeyQuiet::with_gap(Instant::now(), self.timing().approval_quiet);
        }

        // A question closed, or another came in front: the card that left
        // is told (its Lua state goes), and a new one starts fresh. Cheap
        // when the question in front did not change.
        self.sync_question_card();
        // A replacement of the approval surface owns the card: the mode
        // stays off and the keys stay where they were (the draw path drives
        // the replacement instead, and settles the mode there).
        if is_approval_requested && self.surface.mode != "approval" && !self.lua.approval_replaced()
        {
            self.surface.mode_before_approval = Some(self.surface.mode.clone());
            self.surface.mode = "approval".to_string();
            // Each new batch starts at the compact overlay size, unscrolled.
            self.surface.approval_expanded = false;
            self.surface.scroll_offsets.remove("input");
        }

        // Keep the "Thinking…" spinner armed across the whole post-tool window.
        // After an assistant message that requested tools, the turn is not
        // done: the daemon runs the tools and then calls the model again for
        // post-tool inference. `tools_executing` stays set across that entire
        // window (until the next AssistantMessageStart or a turn-ending event),
        // but the daemon emits no content during the post-tool inference gap —
        // so without re-arming the timer the activity indicator goes dark and
        // the turn looks idle/finished while the model is still inferring.
        //
        // The pre-reduce intercept above clears `waiting_since` on every
        // content/turn-end event, so this runs after reduce to re-establish it
        // whenever the model is genuinely working. We deliberately do NOT arm
        // the spinner while a tool approval is pending: there the turn is
        // blocked on the user, not the model, and the approval status/modal
        // should show instead.
        let approval_pending = !self.snapshot.approval.batch.is_empty();
        if self.surface.mode == "approval" && !approval_pending {
            self.surface.mode = self
                .surface
                .mode_before_approval
                .take()
                .unwrap_or_else(|| "insert".to_string());
        }
        let model_working = (self.snapshot.transcript.streaming.tools_executing
            || !self.snapshot.transcript.streaming.tool_uses.is_empty())
            && !approval_pending;
        if approval_pending {
            self.surface.waiting_since = None;
        } else if model_working && self.surface.waiting_since.is_none() {
            self.surface.waiting_since = Some(Instant::now());
        }

        // A command typed during the turn runs once the turn is over and no
        // message waits behind it: the daemon starts the next queued message
        // right after `TurnReady`, and the command would meet that turn.
        if is_turn_ready
            && self.snapshot.queue.is_empty()
            && !self.surface.deferred_commands.is_empty()
        {
            let text = self.surface.deferred_commands.remove(0);
            let text = text.trim().to_string();
            if !text.is_empty() {
                self.handle_user_input(text).await?;
            }
            if let Some(next) = self.surface.deferred_commands.first() {
                self.snapshot.daemon.status = self.deferred_status(&next.clone());
            }
        }

        Ok(())
    }
}
