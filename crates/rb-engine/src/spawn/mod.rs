//! Child agents: the spawn service, the backends that run children, and the
//! tools a session starts them with.
//!
//! Every spawn takes one path. [`authorize_spawn`] decides it from where the
//! parent sits in the agent tree, the provider is resolved and checked, the
//! `agent.spawn` hooks may refuse it, and only then does the run enter the
//! service's table and the parent's clients hear `ChildSpawned`. The backend
//! runs the child. Whatever happens next, the run leaves the table with an
//! outcome and the parent's clients hear `ChildFinished`.

mod apply;
mod approvals;
mod backend;
mod fork;
mod list_models;
mod message_journal;
mod messaging;
mod permits;
mod result;
pub(crate) mod routing;
mod service;
mod tools;
pub(crate) mod worktrees;

pub use apply::AppliedChanges;
pub(crate) use backend::{InProcessBackend, mode_leniencies};
pub use rb_script::spawn::{ChildOutcome, ChildRun, SpawnBackend};
pub(crate) use result::{ResultSlot, SubmitResultTool};
pub use service::{EndedRun, ResolveChildError, RunOutcome, RunView, SpawnService};
pub(crate) use tools::{SessionRoots, SpawnResultCap};

use crate::{Engine, SessionRuntime};
use anyhow::{Result, anyhow};
use rb_agent::agents::{ChildPlan, SpawnContext, authorize_spawn};
use rb_agent::agents::{SpawnRequest, SpawnResult};
use rb_ipc::ServerEvent;
use rb_schema::hook::{AgentFinishCtx, AgentStatus, SpawnCtx, SpawnVerdict};
use rb_schema::transcript::AgentNoticeStatus;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// All start paths carry the tree's capacity reservation until the run
/// takes its place. A resume also holds the child's session claim.
pub(crate) struct PreparedRun {
    backend: Arc<dyn SpawnBackend>,
    resume: Option<ResumeStart>,
    slot: service::LiveSlot,
}

/// What the lead gets back from a child with its own lifetime. Input
/// during a foreground wait turns it into an ordinary background launch.
enum Launch {
    Running {
        id: String,
        alias: String,
        queued: bool,
    },
    Finished {
        id: String,
        outcome: RunOutcome,
    },
}

impl Engine {
    pub(crate) async fn refresh_spawn_permits(&self, root: &str) -> Arc<permits::Permits> {
        loop {
            let runtime = self.get_runtime(root).await;
            let limit = match &runtime {
                Some(runtime) => self.spawns.options(&runtime.host).max_concurrent,
                None => self.settings.read(|s| s.max_concurrent_spawns).await,
            };
            #[cfg(test)]
            self.spawns.pause_refresh().await;
            // Read Lua options outside the registry lock, then reject a snapshot
            // replaced meanwhile. Publication and limiter updates share this lock.
            let runtimes = self.sessions.runtimes().await;
            let current = runtimes.get(root);
            let unchanged = match (runtime.as_ref(), current) {
                (Some(before), Some(now)) => Arc::ptr_eq(before, now),
                (None, None) => true,
                _ => false,
            };
            if unchanged {
                return self.spawns.permits(root, limit);
            }
        }
    }
    /// Spawn a child agent of `request.parent_session_id`, outside any turn,
    /// and wait for it. Teams start their members this way. The parent is a
    /// top-level session in its current mode.
    pub async fn spawn_child(self: Arc<Self>, request: SpawnRequest) -> Result<SpawnResult> {
        let parent = self
            .top_level_spawn_context(&request.parent_session_id)
            .await?;
        self.spawn_foreground(&parent, request, CancellationToken::new())
            .await
    }

    /// Where a top-level session sits in the agent tree: at the root, in its
    /// current mode and on its current provider.
    pub(crate) async fn top_level_spawn_context(&self, session_id: &str) -> Result<SpawnContext> {
        let runtime = self
            .get_runtime(session_id)
            .await
            .ok_or_else(|| anyhow!("parent session {session_id} has no permission runtime"))?;
        let slot = self.providers.selection(session_id).await;
        let mut context = SpawnContext::top_level(
            session_id,
            (&slot.name, &slot.model),
            &runtime.current_mode().await,
            mode_leniencies(&runtime.engine),
            self.spawns.options(&runtime.host).max_depth as u8,
        );
        // Lua callbacks and team members may start while a turn owns the
        // session. Never wait on that lock during a child launch.
        context.effort = match self.session_choice_now(session_id) {
            Some(effort) => effort,
            // The parent runtime can precede its record after a restart.
            // An unavailable preference must not block a saved child.
            None => self
                .store
                .peek(session_id)
                .await
                .ok()
                .and_then(|record| record.reasoning_effort),
        }
        .or_else(|| {
            runtime
                .lead_agent()
                .and_then(|agent| agent.model.reasoning_effort)
        });
        Ok(context)
    }

    /// Start the child `request` asks for under `parent` and wait for it. A
    /// refused spawn is an `Err`. A child that ran is a `SpawnResult`, an
    /// error one when it failed or was cancelled through `cancel`.
    pub(crate) async fn spawn_foreground(
        self: Arc<Self>,
        parent: &SpawnContext,
        request: SpawnRequest,
        cancel: CancellationToken,
    ) -> Result<SpawnResult> {
        self.spawn_foreground_on(parent, request, cancel, None)
            .await
    }

    /// [`Engine::spawn_foreground`] on the backend `backend` names, for a
    /// script's `rb.spawn.run`. `None` leaves the choice to the agent and the
    /// default.
    pub(crate) async fn spawn_foreground_on(
        self: Arc<Self>,
        parent: &SpawnContext,
        request: SpawnRequest,
        cancel: CancellationToken,
        backend: Option<&str>,
    ) -> Result<SpawnResult> {
        let _operation = self.admit_operation()?;
        let (plan, prepared) = self.prepare_spawn(parent, &request, backend).await?;
        let child_session_id = plan.child_session_id.clone();
        let agent = plan.agent.name.clone();
        let outcome = self.run_child(plan, prepared, cancel, false).await;
        Ok(SpawnResult {
            child_session_id,
            agent,
            alias: outcome.alias.clone(),
            status: outcome.status,
            is_error: outcome.is_error(),
            output: outcome.output,
            elapsed_seconds: outcome.elapsed.as_secs(),
            usage: outcome.usage,
            result: outcome.result,
            changes: outcome.changes,
        })
    }

    /// Start the child `request` asks for under `parent` in the background
    /// and return its id and alias; the id is its session's. Refused spawns
    /// fail here, before anything runs. When the child ends, its notice goes
    /// to the parent: with the parent's next request, or as a wake if it is
    /// idle.
    #[cfg(test)]
    pub(crate) async fn spawn_background(
        self: Arc<Self>,
        parent: &SpawnContext,
        request: SpawnRequest,
    ) -> Result<(String, String)> {
        let operation = self.admit_operation()?;
        let (plan, prepared) = self.prepare_spawn(parent, &request, None).await?;
        self.start_background_run(plan, prepared, operation).await
    }

    /// The body of a background start: the run is in the table before this
    /// returns, so the id is good at once, and the note that tells the
    /// parent how it ended is queued in a task of its own. `resume` says
    /// this is another turn of a finished child, not a fresh one.
    async fn start_background_run(
        self: Arc<Self>,
        plan: ChildPlan,
        prepared: PreparedRun,
        operation: crate::Operation,
    ) -> Result<(String, String)> {
        match self
            .start_independent_run(plan, prepared, operation, None)
            .await
        {
            Launch::Running { id, alias, .. } => Ok((id, alias)),
            Launch::Finished { .. } => unreachable!("only a foreground call waits"),
        }
    }

    /// Register before the first poll. A lead's explicit foreground wait
    /// drives the very same future a background launch would. On input we
    /// transfer it, including the admission guard, to the daemon. No restart,
    /// no gap between checking for completion and relinquishing the wait.
    async fn start_independent_run(
        self: Arc<Self>,
        plan: ChildPlan,
        prepared: PreparedRun,
        operation: crate::Operation,
        wait: Option<&CancellationToken>,
    ) -> Launch {
        let id = plan.child_session_id.clone();
        let agent = plan.agent.name.clone();
        let parent_session_id = plan.lineage.parent_session_id.clone();
        let root_session_id = plan.lineage.root_session_id.clone();
        let focus = plan.focus.clone();
        let cap = self.result_cap(&parent_session_id).await;
        // Not a child of the turn's token: a background child outlives the
        // turn that started it, until it is cancelled or its parent closes.
        let cancel = CancellationToken::new();
        // In the table before this returns, so the id is good at once.
        let facts = service::RunPlanFacts::of(&plan);
        let alias = match &prepared.resume {
            // Same id and alias as the first run, fresh token, unreported.
            Some(start) => self.spawns.reopen(
                &id,
                &parent_session_id,
                &root_session_id,
                &agent,
                &focus,
                &start.saved_alias(),
                true,
                cancel.clone(),
                facts,
            ),
            None => self.spawns.register(
                &id,
                &parent_session_id,
                &root_session_id,
                &agent,
                &focus,
                true,
                cancel.clone(),
                facts,
            ),
        };
        self.spawns
            .set_model(&id, &format!("{}/{}", plan.provider, plan.model));
        // Which run of the child session this is, for the end notice: a
        // resumed run's notice must not collide with, or be mistaken for,
        // the run before it.
        let generation = self.spawns.generation(&id);
        let mut run = Box::pin(self.clone().run_child(plan, prepared, cancel, true));
        let mut queued = false;
        if let Some(turn) = wait {
            self.spawns.set_waiting(&id, true);
            tokio::select! {
                biased;
                outcome = &mut run => {
                    // Finish hooks and the lifecycle announcement have also
                    // completed. The tool result alone reports this run.
                    self.spawns.runs().remove(&id);
                    return Launch::Finished { id, outcome };
                }
                stop = self.foreground_interrupted(&parent_session_id, turn) => queued = stop,
            }
            self.spawns.set_waiting(&id, false);
        }
        let detached = wait.is_some();
        let run_id = id.clone();
        tokio::spawn(async move {
            let _operation = operation;
            if detached {
                self.push_roster(&parent_session_id).await;
            }
            let outcome = run.await;
            self.queue_run_notice(
                &parent_session_id,
                &run_id,
                &agent,
                generation,
                outcome,
                cap,
            )
            .await;
        });
        Launch::Running { id, alias, queued }
    }

    /// As in `wait`, read pending input after subscribing, and leave delivery
    /// to the turn loop. A queued turn needs this one to stop first.
    async fn foreground_interrupted(&self, parent: &str, turn: &CancellationToken) -> bool {
        let mut news = self.inbox.subscribe(parent);
        let queue = self.session_queue(parent).await;
        let notes = self.inject_queue(parent);
        loop {
            news.borrow_and_update();
            // A child asking for guidance can itself be waiting for a reply.
            // Its message goes to the parent's next request just like a steer.
            if turn.is_cancelled() || queue.has_steers() || notes.has_actionable_message() {
                return false;
            }
            if queue.has_queued() {
                return true;
            }
            tokio::select! {
                () = turn.cancelled() => return false,
                changed = news.changed() => if changed.is_err() { return false; },
            }
        }
    }

    /// Queue the note that tells the parent's model how a background child
    /// ended. It carries the same result payload the tools answer with, so
    /// the model reads one shape whoever reports the end. The running turn
    /// takes it with its next request, or the idle parent is woken with it.
    /// The note belongs to one run of the child — `generation` says which —
    /// so a resumed run's notice is its own: a different key, and a claim
    /// that only ever reports the run it was queued for. A wait that
    /// already reported the end claims it first, and then it is not
    /// delivered. What the child wrote is not the parent's to trust: it is
    /// scanned and marked.
    async fn queue_run_notice(
        self: Arc<Self>,
        parent_session_id: &str,
        run_id: &str,
        agent: &str,
        generation: u64,
        outcome: RunOutcome,
        cap: usize,
    ) {
        let payload = outcome.payload(run_id, cap);
        let text = rb_providers::model_text::format_agent_notice_payload(
            run_id,
            agent,
            &outcome.alias,
            outcome.status,
            outcome.elapsed.as_secs(),
            &payload.to_string(),
        );
        let spec = rb_schema::hook::NoteSpec::new(
            format!(
                "agent.{}-g{generation}",
                crate::jobs::shell::note_name(run_id)
            ),
            text,
        )
        .kind("agent")
        .untrusted();
        let (looks, takes) = (self.clone(), self.clone());
        let (look_run, take_run) = (run_id.to_string(), run_id.to_string());
        let claim = rb_agent::inject::Claim::new(
            move || looks.spawns.report_pending(&look_run, generation),
            move || takes.claim_agent_notice(&take_run, generation),
        );
        self.queue_core_note(parent_session_id.to_string(), spec, true, Some(claim))
            .await;
    }

    /// Resume the finished child `ask` names under `parent` and wait for the
    /// run. The child runs another turn in its own session, with its
    /// history: a refusal is an `Err`, a run that happened is a
    /// [`SpawnResult`], an error one when it failed or was cancelled
    /// through `cancel`.
    #[cfg(test)]
    pub(crate) async fn resume_foreground(
        self: Arc<Self>,
        parent: &SpawnContext,
        ask: &ResumeAsk,
        parent_tool_use_id: Option<String>,
        cancel: CancellationToken,
    ) -> Result<SpawnResult> {
        let _operation = self.admit_operation()?;
        let (mut plan, prepared) = self.prepare_resume(parent, ask).await?;
        plan.parent_tool_use_id = parent_tool_use_id;
        let child_session_id = plan.child_session_id.clone();
        let agent = plan.agent.name.clone();
        let outcome = self.run_child(plan, prepared, cancel, false).await;
        Ok(SpawnResult {
            child_session_id,
            agent,
            alias: outcome.alias.clone(),
            status: outcome.status,
            is_error: outcome.is_error(),
            output: outcome.output,
            elapsed_seconds: outcome.elapsed.as_secs(),
            usage: outcome.usage,
            result: outcome.result,
            changes: outcome.changes,
        })
    }

    /// Resume the finished child `ask` names under `parent` in the
    /// background and return its id and alias. Its end reaches the parent
    /// as a background child's does: a notice with its next request, or a
    /// wake.
    pub(crate) async fn resume_background(
        self: Arc<Self>,
        parent: &SpawnContext,
        ask: &ResumeAsk,
    ) -> Result<(String, String)> {
        let operation = self.admit_operation()?;
        let (plan, prepared) = self.prepare_resume(parent, ask).await?;
        self.start_background_run(plan, prepared, operation).await
    }

    /// Resume the finished child `child_session_id` of `parent_session_id`,
    /// asked by the parent's attached owner `client_id` through IPC. The
    /// child runs another turn in the background, in its own session with
    /// its history; the parent hears `ChildFinished` and gets a notice or a
    /// wake, as for a background child. `action_id` makes a retried request
    /// report the run it started instead of running another turn.
    pub async fn resume_child(
        self: Arc<Self>,
        parent_session_id: &str,
        child_session_id: &str,
        client_id: u64,
        action_id: &str,
        message: &str,
    ) -> Result<Vec<ServerEvent>> {
        anyhow::ensure!(
            !action_id.is_empty() && action_id.len() <= 128,
            "invalid action id"
        );
        anyhow::ensure!(
            !message.trim().is_empty() && message.len() <= 64 * 1024,
            "message must be 1..65536 bytes"
        );
        // A client resumes only the children of a top-level session. A
        // session that is itself a child runs under its parent's authority:
        // an IPC resume of its children would re-derive that authority from
        // the top of the tree, as though the child-parent were the lead —
        // a fresh depth, the lead's tool set, its own budget. Its model
        // resumes its children itself, through its spawn tool.
        //
        // The live record decides while the session is open, read without
        // waiting for a turn that holds it; otherwise the saved record does.
        // One that cannot be read refuses the resume: the check never
        // fails open.
        anyhow::ensure!(
            !self.session_is_a_child(parent_session_id).await?,
            "only a top-level session's children may be resumed from a client: \
             {:?} is itself a child, and its parent drives its runs",
            parent_session_id
        );
        let bus = self
            .get_bus(parent_session_id)
            .await
            .ok_or_else(|| anyhow!("parent unavailable"))?;
        anyhow::ensure!(
            bus.is_input_owner(client_id),
            "parent input ownership required"
        );
        self.resume_for_owner(parent_session_id, child_session_id, action_id, message)
            .await
    }

    /// Resume the finished child `child_session_id` of `parent_session_id`
    /// with `message`, for the input owner of their tree (the caller checked
    /// that). The parent's authority is the resume's: a top-level parent's
    /// as it stands, a live child parent's own spawn context, so a resume at
    /// any depth runs as the parent's model would start it, and the parent
    /// hears it end. A parent that is a child no longer running has no
    /// authority left to give: that resume is refused.
    pub(crate) async fn resume_for_owner(
        self: Arc<Self>,
        parent_session_id: &str,
        child_session_id: &str,
        action_id: &str,
        message: &str,
    ) -> Result<Vec<ServerEvent>> {
        anyhow::ensure!(
            !action_id.is_empty() && action_id.len() <= 128,
            "invalid action id"
        );
        anyhow::ensure!(
            !message.trim().is_empty() && message.len() <= 64 * 1024,
            "message must be 1..65536 bytes"
        );
        let parent = match self.spawns.context_of(parent_session_id) {
            Some(context) => context,
            None if self.session_is_a_child(parent_session_id).await? => anyhow::bail!(
                "the agent that started {child_session_id} is not running: \
                 run that one again first"
            ),
            None => self.top_level_spawn_context(parent_session_id).await?,
        };
        let (remembered, first) =
            self.spawns
                .claim_resume_action(parent_session_id, action_id, child_session_id);
        if !first {
            // A request with this action id already resumed this child:
            // report where that run stands, start nothing.
            return Ok(vec![ServerEvent::RunList {
                runs: self.spawns.roster_of(parent_session_id),
            }]);
        }
        let (_, workspace_roots) = self.parent_workspace(parent_session_id).await;
        // A live parent's refusal zones carry down; a top-level parent holds
        // none of its own.
        let write_refusals = self
            .get_runtime(parent_session_id)
            .await
            .map(|runtime| runtime.write_refusals.clone())
            .unwrap_or_default();
        let ask = ResumeAsk {
            name: remembered,
            effort: None,
            task: message.to_string(),
            agent: None,
            output_schema: None,
            workspace_roots,
            write_refusals,
            // The owner asks here, and may resume a child it stopped.
            refuse_owner_stopped: false,
        };
        match self.clone().resume_background(&parent, &ask).await {
            Ok(_) => Ok(vec![ServerEvent::RunList {
                runs: self.spawns.roster_of(parent_session_id),
            }]),
            Err(error) => {
                self.spawns
                    .forget_resume_action(parent_session_id, action_id, child_session_id);
                Err(error)
            }
        }
    }

    /// A message for the finished child `child_id` (`SubmitInput` to a
    /// session that is not live): it runs again with the message, as an
    /// idle session starts a turn with one. Text only: a resume takes no
    /// picture. The answer says the message started a run. Boxed: a turn
    /// can submit input, and a resume ends in turns, so the future's type
    /// must not be its own.
    pub(crate) fn submit_to_finished_child<'a>(
        self: Arc<Self>,
        child_id: &'a str,
        submission: crate::turns::Submission,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<ServerEvent>> + Send + 'a>> {
        Box::pin(async move { self.finished_child_input(child_id, submission).await })
    }

    async fn finished_child_input(
        self: Arc<Self>,
        child_id: &str,
        submission: crate::turns::Submission,
    ) -> Result<ServerEvent> {
        let parent = self
            .store
            .peek(child_id)
            .await
            .ok()
            .and_then(|record| record.parent_id)
            .ok_or_else(|| anyhow!("no live session: {child_id}"))?;
        anyhow::ensure!(
            submission.images.is_empty(),
            "a finished agent runs again on text only: send the message without pictures"
        );
        let client_msg_id = if submission.client_msg_id.is_empty() {
            uuid::Uuid::new_v4().to_string()
        } else {
            submission.client_msg_id.clone()
        };
        self.resume_for_owner(&parent, child_id, &client_msg_id, &submission.content)
            .await?;
        Ok(ServerEvent::InputAdmitted {
            session_id: child_id.to_string(),
            client_msg_id,
            seq: 0,
            delivery: submission.delivery,
            outcome: rb_ipc::Admission::Started,
            note: (!submission.mentions.is_empty())
                .then(|| "the agent runs again with the text; file mentions stay text".to_string()),
        })
    }

    /// Remember that the owner stopped child `child_id` through a client:
    /// in memory, which a closing parent does not clear, and in a marker
    /// file of the child's session, which a restart does not. The marker is
    /// missing only for a child with no session on disk yet, and the end of
    /// its run writes it then.
    pub(crate) async fn record_owner_stop(&self, child_id: &str) {
        self.spawns.mark_owner_stopped(child_id);
        self.persist_owner_stop(child_id).await;
    }

    /// Write the marker of an owner stop that the daemon remembers.
    pub(crate) async fn persist_owner_stop(&self, child_id: &str) {
        if !self.spawns.owner_stopped(child_id) {
            return;
        }
        let Some(dir) = self.store.session_dir(child_id) else {
            return;
        };
        if let Err(error) = tokio::fs::write(
            dir.join(rb_agent::session::layout::STOPPED_BY_OWNER_FILE),
            b"",
        )
        .await
        {
            tracing::warn!(child = %child_id, %error, "could not save that the owner stopped the child");
        }
    }

    /// Whether the owner stopped the last run of `child_id`: a daemon that
    /// remembers it, or the marker of its session.
    pub(crate) async fn owner_stopped(&self, child_id: &str) -> bool {
        if self.spawns.owner_stopped(child_id) {
            return true;
        }
        match self.store.session_dir(child_id) {
            Some(dir) => {
                tokio::fs::try_exists(dir.join(rb_agent::session::layout::STOPPED_BY_OWNER_FILE))
                    .await
                    .unwrap_or(false)
            }
            None => false,
        }
    }

    /// A new run of the child starts: the stop of the run before it is
    /// settled.
    async fn clear_owner_stop(&self, child_id: &str) {
        self.spawns.clear_owner_stopped(child_id);
        if let Some(dir) = self.store.session_dir(child_id) {
            let _ =
                tokio::fs::remove_file(dir.join(rb_agent::session::layout::STOPPED_BY_OWNER_FILE))
                    .await;
        }
    }

    /// The working directory and workspace roots of `parent_session_id` as
    /// they stand now, not the ones a child's own record saved. The live
    /// record is read only when nothing holds it: a turn of the parent keeps
    /// the record across its provider requests, and a resume must never wait
    /// out the parent's turn. The record as last saved is the authority that
    /// turn itself runs under.
    pub(crate) async fn parent_workspace(
        &self,
        parent_session_id: &str,
    ) -> (Option<String>, Vec<rb_schema::session::WorkspaceRoot>) {
        let facts = |record: &rb_agent::session::SessionRecord| {
            (record.working_dir.clone(), record.workspace_roots.clone())
        };
        match self.get_session(parent_session_id).await {
            Some(record) => match record.try_lock() {
                Ok(guard) => facts(&guard),
                Err(_) => self
                    .store
                    .peek(parent_session_id)
                    .await
                    .map(|record| facts(&record))
                    .unwrap_or_default(),
            },
            None => Default::default(),
        }
    }

    /// Whether `id` names a session that is itself a child. The live
    /// record decides while the session is open — read with `try_lock`, so
    /// a running turn of it cannot make this wait — and the saved record
    /// otherwise. A record that is live but locked (a turn of it runs) is
    /// answered from the run table, which never waits. A closed session's
    /// record that cannot be read is an error, not a pass: callers refuse
    /// rather than let the check fail open.
    async fn session_is_a_child(&self, id: &str) -> Result<bool> {
        if let Some(record) = self.get_session(id).await {
            return Ok(match record.try_lock() {
                Ok(guard) => guard.parent_id.is_some(),
                Err(_) => self.spawns.is_child_session(id),
            });
        }
        let record = self.store.peek(id).await.map_err(|e| {
            anyhow!("the record of session {id} could not be read to check whether it is itself a child: {e}")
        })?;
        Ok(record.parent_id.is_some())
    }

    /// Decide a resume of the finished child `ask` names under `parent`:
    /// authorize it as a new spawn under current policy — the allowlist,
    /// the depth, the mode, the `agent.spawn` hooks — then pin it back to
    /// the child's own session, history and spawn facts. Authority is
    /// re-derived; nothing is resurrected from the old run. Nothing is
    /// registered yet, so a refusal leaves nothing behind.
    pub(crate) async fn prepare_resume(
        self: &Arc<Self>,
        parent: &SpawnContext,
        ask: &ResumeAsk,
    ) -> Result<(ChildPlan, PreparedRun)> {
        anyhow::ensure!(!ask.task.trim().is_empty(), "a resume needs a task");
        let child_id = self
            .resolve_saved_child(&parent.session_id, &ask.name)
            .await?;
        if self
            .spawns
            .view(&child_id)
            .is_some_and(|view| view.outcome.is_none())
        {
            anyhow::bail!(
                "child {:?} is still running: wait for it with wait, or stop it with \
                 spawn_cancel, before resuming it",
                ask.name
            );
        }
        // The child is claimed for this resume before the first await that
        // follows, atomically: a second resume — another call of the same
        // batch, an IPC request racing the tool call — finds the gate held
        // and is refused, whether the first run is going or winding down.
        // The claim is a drop guard, so it goes back however this resume
        // leaves the awaiting: refused, dropped mid-flight (a cancelled
        // turn's tool call), panicked. A run that starts carries it until
        // its session is forgotten.
        let claim = self.spawns.try_claim_child_run(&child_id).ok_or_else(|| {
            anyhow!(
                "child {:?} is already running or being resumed: wait for that run to end \
                     before starting another",
                ask.name
            )
        })?;
        self.prepare_resume_claimed(parent, ask, child_id.clone(), claim)
            .await
    }

    /// [`Engine::prepare_resume`] once the child `child_id` is claimed: the
    /// checks and the plan, released by the caller when any of them refuses.
    async fn prepare_resume_claimed(
        self: &Arc<Self>,
        parent: &SpawnContext,
        ask: &ResumeAsk,
        child_id: String,
        claim: rb_script::spawn::SpawnClaim,
    ) -> Result<(ChildPlan, PreparedRun)> {
        anyhow::ensure!(
            self.get_bus(&child_id).await.is_none(),
            "the child's session is open in this daemon, so it cannot be resumed while it is"
        );
        // The last run's end must have reached the model before another
        // starts. A resume that ran ahead of the notice would leave the
        // parent never hearing how the run it asked about ended, and the
        // two runs' notes would fight over one report. A foreground
        // waiter releases its entry when it returns the tool result.
        if let Some(run) = self.spawns.view(&child_id) {
            anyhow::ensure!(
                run.outcome.is_none() || run.reported,
                "the parent has not heard how the last run of {:?} ended yet: let its \
                 notice reach the model, or report it with wait or spawn_cancel, before \
                 resuming the child",
                ask.name
            );
        }
        let mut record = self
            .store
            .peek(&child_id)
            .await
            .map_err(|e| anyhow!("reading the saved session of {:?}: {e}", ask.name))?;
        anyhow::ensure!(
            record.parent_id.as_deref() == Some(parent.session_id.as_str()),
            "the session of {:?} is not this session's child",
            ask.name
        );
        anyhow::ensure!(
            !(ask.refuse_owner_stopped && self.owner_stopped(&child_id).await),
            "child {:?} was cancelled by the user: only the user resumes it, a message or \
             resume from the model does not",
            ask.name
        );
        let saved = record.spawn.clone().ok_or_else(|| {
            anyhow!(
                "the session of {:?} has no record of the spawn that made it, so it cannot \
                 be resumed. Start a new child for the task instead.",
                ask.name
            )
        })?;
        let child_cwd = record
            .working_dir
            .clone()
            .map(std::path::PathBuf::from)
            .ok_or_else(|| {
                anyhow!(
                    "the saved session of {:?} has no working directory, so it cannot be \
                     resumed",
                    ask.name
                )
            })?;
        let runtime = self.get_runtime(&parent.session_id).await.ok_or_else(|| {
            anyhow!(
                "parent session {} has no permission runtime",
                parent.session_id
            )
        })?;
        let mut parent = parent.clone();
        if let Some(root) = self.get_runtime(&parent.root_session_id).await {
            let depth = self.spawns.options(&root.host).max_depth as u8;
            parent.remaining_depth = parent
                .remaining_depth
                .min(depth.saturating_sub(parent.depth));
        }
        parent.mode = runtime.mode_now();
        let request = SpawnRequest {
            parent_session_id: parent.session_id.clone(),
            agent: ask.agent.clone().unwrap_or_else(|| saved.agent.clone()),
            task: ask.task.clone(),
            title: None,
            cwd: child_cwd,
            mode_override: None,
            provider_override: None,
            model_override: None,
            effort: ask.effort,
            surface: rb_agent::agents::SpawnSurface::Inline,
            // The parent's current roots, not the child's saved ones: a
            // resumed run is authorized as a fresh spawn is, and a
            // directory its last run's approvals added is not standing
            // authority.
            workspace_roots: ask.workspace_roots.clone(),
            parent_tool_use_id: None,
            // The first run's workspace stands: the marker of the child's
            // copy is read below, and a worktree child keeps its copy.
            isolation: None,
            // The zones the parent holds carry to the resumed child, the
            // way they carry to a fresh one.
            write_refusals: ask.write_refusals.clone(),
            // The first run's schema stands unless this one gives one, so a
            // schema child stays one and a prose child stays prose, whatever
            // its agent's definition says now.
            output_schema: ask
                .output_schema
                .clone()
                .or_else(|| saved.output_schema.clone()),
        };
        let mut plan = {
            let registry = runtime.host.agents_registry();
            let registry = registry
                .lock()
                .map_err(|e| anyhow!("agents registry mutex poisoned: {e}"))?;
            authorize_spawn(&parent, &request, &registry)?
        };
        reviewed_mode(&runtime, &mut plan);
        // The first run's schema, whatever the agent's definition says now:
        // `authorize_spawn` fell back to the definition's default only
        // because a request cannot say "no schema".
        if ask.output_schema.is_none() {
            plan.output_schema = saved.output_schema.clone();
        }
        // Fork and context are fixed from the first run: a fork resumed as
        // a task agent would drop its history's shape, a task agent resumed
        // as a fork would take the parent's transcript into a session that
        // never had it.
        if saved.fork != plan.is_fork() {
            let first = saved.agent.as_str();
            if saved.fork {
                anyhow::bail!(
                    "the child ran as a fork of its parent's transcript, and a resume keeps \
                     that: run it as the fork agent {first:?} (its first run), or spawn a new \
                     child for the task"
                );
            }
            anyhow::bail!(
                "the child ran as a task agent, not a fork, and a resume keeps that: run it \
                 as {first:?} (its first run), or fork this session instead"
            );
        }
        // A fork of a top-level session lists what the parent's requests
        // list: the session's own narrowing comes from its lead agent,
        // which its spawn context does not carry.
        if plan.is_fork() && parent.depth == 0 {
            self.inherit_fork_visibility(&runtime, &mut plan);
        }
        // Keep the saved choice when the caller asks for another turn
        // without changing effort. Fork overrides were refused above.
        plan.effort = ask.effort.or(record.reasoning_effort).or(plan.effort);
        // The child keeps its identity, its directory and its scope.
        plan.child_session_id = child_id.clone();
        // The workspace of its first run stands, whatever its agent's
        // definition says now: an isolated child goes back to its own copy,
        // a shared one stays in the parent's tree.
        plan.isolation = saved.isolation;
        if worktrees::isolated(&plan) {
            let marker = self.read_worktree_marker(&child_id).ok_or_else(|| {
                anyhow!(
                    "the child ran in its own workspace copy, which this daemon no longer \
                     knows. Spawn a new child for the task instead."
                )
            })?;
            anyhow::ensure!(
                marker.dir.is_dir(),
                "the child's workspace copy {} is gone. Spawn a new child for the task \
                 instead.",
                marker.dir.display()
            );
            anyhow::ensure!(
                marker.project.is_some()
                    == (plan.isolation == rb_schema::session::SpawnIsolation::ProjectWorktree),
                "the child's checkout type changed"
            );
            if let Some(project) = &marker.project {
                anyhow::ensure!(
                    marker.dir == plan.cwd && marker.dir == self.checkout_dir(&plan),
                    "the child's project worktree moved"
                );
                self.check_project_workspace(
                    &parent,
                    &plan,
                    &marker.workspace,
                    &self.spawns.options(&runtime.host),
                )
                .await?;
                project.verify(&self.exec, &marker.dir).await?;
            }
            let worktree = marker.checkout();
            plan.cwd = worktree.dir.clone();
            plan.workspace_roots = worktrees::isolated_roots_of(&plan, &worktree);
            plan.task = format!("{}{}", worktrees::isolation_note(&worktree), plan.task);
            plan.worktree = Some(worktree);
        }
        // The parent's zones as they stand now, whatever carried in the ask:
        // a resumed child is held to its parent's copy like a fresh one is.
        inherit_write_refusals(&runtime, &mut plan);
        // The saved provider and model stand while they still resolve; when
        // they do not, the normal resolution order (the agent's, then the
        // parent's current) picks, and the run's payload says which it runs
        // on.
        let mut noted_model = None;
        let saved_serves = self
            .providers
            .validate_model(&record.provider_name, &record.model_name)
            .await
            .is_ok()
            && crate::providers::check_switchable(
                &self.providers.registry().await,
                &record.provider_name,
            )
            .is_ok();
        if saved_serves {
            plan.provider = record.provider_name.clone();
            plan.model = record.model_name.clone();
        } else {
            self.providers
                .validate_model(&plan.provider, &plan.model)
                .await?;
            noted_model = Some(format!("{}/{}", plan.provider, plan.model));
        }
        // The tree's live-children cap, as for a fresh spawn: one tree's
        // runs are bounded together.
        let max_live = self.spawns.options(&runtime.host).max_live;
        let slot =
            self.spawns
                .reserve_live(&plan.child_session_id, &parent.root_session_id, max_live)?;
        // Only this daemon can run another turn of one of its sessions, so
        // the resume always runs in-process, whatever a fresh spawn of this
        // agent would choose.
        let backend: Arc<dyn SpawnBackend> = Arc::new(InProcessBackend {
            engine: crate::engine_ref::WeakEngine::new(self),
        });
        let ctx = SpawnCtx {
            session_id: parent.session_id.clone(),
            agent: plan.agent.name.clone(),
            task: plan.task.clone(),
            cwd: plan.cwd.to_string_lossy().into_owned(),
            provider: plan.provider.clone(),
            model: plan.model.clone(),
            mode: plan.mode.clone(),
            backend: backend.name().to_string(),
            depth: u32::from(plan.lineage.depth),
            child_session_id: plan.child_session_id.clone(),
            context: if plan.is_fork() { "fork" } else { "task" }.to_string(),
            isolation: plan.isolation.label().to_string(),
        };
        if let SpawnVerdict::Deny { reason } = runtime.hooks.agent_spawn(&ctx).await {
            return Err(anyhow!(
                "the spawn of {} was refused by a hook: {reason}",
                plan.agent.name
            ));
        }
        record.spawn = Some(saved);
        // Everything that can refuse the resume has. The stop settles here,
        // before the run is in the table: a stop that arrives once the run
        // is live is the run's own, and nothing of the run erases it.
        self.clear_owner_stop(&child_id).await;
        Ok((
            plan,
            PreparedRun {
                backend,
                slot,
                resume: Some(ResumeStart {
                    record: Box::new(record),
                    noted_model,
                    claim,
                }),
            },
        ))
    }

    /// The id of the finished child of `parent` that `name` names: a run or
    /// a roster row while the daemon remembers it, else the saved sessions
    /// on disk, which a restart left as the only record.
    async fn resolve_saved_child(&self, parent: &str, name: &str) -> Result<String> {
        match self.spawns.resolve_child(parent, name) {
            Ok(id) => Ok(id),
            Err(error @ ResolveChildError::Foreign(_)) => Err(anyhow!(error)),
            Err(ResolveChildError::Unknown(_)) => self
                .saved_child_by(parent, name)
                .await?
                .map(|record| record.id)
                .ok_or_else(|| anyhow!("unknown spawn_id or alias: {name}")),
        }
    }

    /// The saved child of `parent` that `name` names, from the sessions on
    /// disk: by session id first, then by the alias its spawn recorded.
    /// `None` when no saved child of `parent` answers to `name`. Aliases
    /// repeat across daemon lifetimes, so more than one saved child may
    /// carry the one asked for: that is an error naming them, not a quiet
    /// pick of the first.
    async fn saved_child_by(
        &self,
        parent: &str,
        name: &str,
    ) -> Result<Option<rb_agent::session::SessionRecord>> {
        let children: Vec<_> = self
            .store
            .list()
            .await?
            .into_iter()
            .filter(|entry| entry.parent_id.as_deref() == Some(parent))
            .collect();
        if let Some(entry) = children.iter().find(|entry| entry.id == name) {
            return self.store.peek(&entry.id).await.map(Some);
        }
        let mut by_alias: Vec<rb_agent::session::SessionRecord> = Vec::new();
        for entry in children {
            match self.store.peek(&entry.id).await {
                Ok(record) => {
                    if record
                        .spawn
                        .as_ref()
                        .is_some_and(|spawn| spawn.alias == name)
                    {
                        by_alias.push(record);
                    }
                }
                Err(error) => tracing::warn!(
                    child = %entry.id,
                    %error,
                    "skipping an unreadable child session"
                ),
            }
        }
        match by_alias.len() {
            0 => Ok(None),
            1 => Ok(by_alias.pop()),
            _ => {
                let ids: Vec<&str> = by_alias.iter().map(|record| record.id.as_str()).collect();
                anyhow::bail!(
                    "alias {name:?} names more than one saved child of this session \
                     ({ids}): resume it by the child's session id instead",
                    ids = ids.join(", ")
                );
            }
        }
    }

    /// The cap a spawn result's `output` is cut to for `session_id`:
    /// `rb.opt.tools.max_result_chars`, else the engine's setting.
    async fn result_cap(&self, session_id: &str) -> usize {
        let fallback = self.settings.read(|s| s.max_tool_result_chars).await;
        match self.get_runtime(session_id).await {
            Some(runtime) => runtime.host.configured_tool_result_chars(fallback),
            None => fallback,
        }
    }

    /// Decide `request` under `parent` and resolve what the child runs on.
    /// Nothing is registered yet, so a refusal leaves nothing behind.
    pub(crate) async fn prepare_spawn(
        self: &Arc<Self>,
        parent: &SpawnContext,
        request: &SpawnRequest,
        backend: Option<&str>,
    ) -> Result<(ChildPlan, PreparedRun)> {
        let runtime = self.get_runtime(&parent.session_id).await.ok_or_else(|| {
            anyhow!(
                "parent session {} has no permission runtime",
                parent.session_id
            )
        })?;
        let mut parent = parent.clone();
        if let Some(root) = self.get_runtime(&parent.root_session_id).await {
            let depth = self.spawns.options(&root.host).max_depth as u8;
            parent.remaining_depth = parent
                .remaining_depth
                .min(depth.saturating_sub(parent.depth));
        }
        parent.mode = runtime.mode_now();
        let mut plan = {
            let registry = runtime.host.agents_registry();
            let registry = registry
                .lock()
                .map_err(|e| anyhow!("agents registry mutex poisoned: {e}"))?;
            authorize_spawn(&parent, request, &registry)?
        };
        reviewed_mode(&runtime, &mut plan);
        // The parent's zones carry to the child whatever asked for the spawn:
        // a request that names its own zones keeps them, and a Lua tool, a
        // hook or a team that names none gets the ones its session works
        // under instead of starting from none.
        inherit_write_refusals(&runtime, &mut plan);
        // The tree's live-children cap, whatever depth the new child sits
        // at: one tree's runs are bounded together.
        let max_live = self.spawns.options(&runtime.host).max_live;
        let slot =
            self.spawns
                .reserve_live(&plan.child_session_id, &parent.root_session_id, max_live)?;

        if plan.is_fork() {
            // The fork replays the parent's prefix, so the context it
            // inherits has to fit the window beside the work ahead of it.
            // The parent's record is read without its lock: the turn that
            // holds it saved the transcript before it ran this tool call.
            let options = self.spawns.options(&runtime.host);
            let record = self
                .store
                .peek(&parent.session_id)
                .await
                .map_err(|e| anyhow!("reading the parent session for a fork: {e}"))?;
            let estimate = rb_agent::context::compact::context_estimate(&record);
            if let Some(window) = self
                .model_catalog()
                .context_window(&plan.provider, &plan.model)
            {
                let limit = options.fork_max_context * f64::from(window);
                if f64::from(estimate) > limit {
                    return Err(anyhow!(
                        "fork refused: this session's context is about {estimate} of its \
                         {window}-token window, over the rb.opt.spawn.fork_max_context \
                         limit of {}. Spawn a task agent instead (it sees only the task) \
                         or compact first.",
                        options.fork_max_context
                    ));
                }
            }
            // A top-level session's own narrowing comes from its lead agent,
            // which its spawn context does not carry: the fork's requests
            // must list what the parent's listed, so take it from there.
            if parent.depth == 0 {
                self.inherit_fork_visibility(&runtime, &mut plan);
            }
        }

        let infer = routing::apply(&runtime.host.model_options(), &parent, request, &mut plan)?;
        if infer {
            let providers = self.providers.registry().await;
            // A known provider prefix qualifies a slug. Otherwise preserve
            // embedded slashes, e.g. an OpenRouter organization/model.
            if let Some((provider, name)) = plan.model.split_once('/')
                && providers.iter().any(|p| p.name == provider && p.registered)
            {
                plan.provider = provider.to_owned();
                plan.model = name.to_owned();
            } else if parent.depth == 0
                && request.parent_tool_use_id.is_some()
                && plan.agent.model.provider.is_none()
                && let Some((provider, model)) =
                    list_models::resolve_family(self, &parent.session_id, &plan.model).await?
            {
                plan.provider = provider;
                plan.model = model;
            } else if plan.agent.model.provider.is_none()
                && let Some(inferred) = rb_providers::provider_for_model(&plan.model, &providers)
                && inferred != plan.provider
            {
                tracing::info!(
                    from = %plan.provider,
                    to = %inferred,
                    model = %plan.model,
                    "inferred provider from model override"
                );
                plan.provider = inferred;
            }
        }
        // A model the provider does not serve fails here with the known
        // list, instead of as a 400 from the upstream API mid-run.
        self.providers
            .validate_model(&plan.provider, &plan.model)
            .await?;

        let agent_backend = runtime.host.agents().backend_of(&plan.agent.name);
        let backend = self.choose_backend(&runtime, backend, agent_backend.as_deref())?;
        if plan.is_fork() && backend.name() != crate::script::api::spawn::IN_PROCESS {
            return Err(anyhow!(
                "fork agents run in-process: the {} backend cannot hand the child its \
                 parent's context. Spawn a task agent for it, or leave the backend out.",
                backend.name()
            ));
        }
        // The copy belongs to the child's session: the sweep that keeps the
        // copies bounded works through the store, and the marker lives as
        // long as the session does. A backend whose child owns no session
        // there (a Lua one runs it out of process) would leave the copy to
        // be swept while it runs, so it is refused until the backend owns
        // its child's session.
        if worktrees::isolated(&plan) && backend.name() != crate::script::api::spawn::IN_PROCESS {
            return Err(anyhow!(
                "an isolated workspace needs a child this engine owns a session for, and \
                 the {} backend runs its child without one: nothing would keep the copy. \
                 Leave the backend out (the child runs in-process) or spawn it in the \
                 shared workspace.",
                backend.name()
            ));
        }
        let ctx = SpawnCtx {
            session_id: parent.session_id.clone(),
            agent: plan.agent.name.clone(),
            task: plan.task.clone(),
            cwd: if worktrees::isolated(&plan) {
                self.checkout_dir(&plan)
            } else {
                plan.cwd.clone()
            }
            .to_string_lossy()
            .into_owned(),
            provider: plan.provider.clone(),
            model: plan.model.clone(),
            mode: plan.mode.clone(),
            backend: backend.name().to_string(),
            depth: u32::from(plan.lineage.depth),
            child_session_id: plan.child_session_id.clone(),
            context: if plan.is_fork() { "fork" } else { "task" }.to_string(),
            isolation: plan.isolation.label().to_string(),
        };
        if let SpawnVerdict::Deny { reason } = runtime.hooks.agent_spawn(&ctx).await {
            return Err(anyhow!(
                "the spawn of {} was refused by a hook: {reason}",
                plan.agent.name
            ));
        }
        // The isolated workspace is made after the hook, so a refusal
        // leaves nothing behind. The hook sees the copy the child would run
        // in as its `cwd`: the path the engine is about to make.
        if worktrees::isolated(&plan) {
            let options = self.spawns.options(&runtime.host);
            self.create_child_worktree(&parent, &mut plan, &options)
                .await?;
            if let Some(worktree) = plan.worktree.clone() {
                plan.task = format!("{}{}", worktrees::isolation_note(&worktree), plan.task);
            }
        }
        Ok((
            plan,
            PreparedRun {
                backend,
                slot,
                resume: None,
            },
        ))
    }

    /// What a fork of a top-level session lists: the same tools as the
    /// parent's own requests, whose narrowing comes from its lead agent
    /// (which the spawn context does not carry). A fork with a schema also
    /// gets the tool it hands its result in with.
    fn inherit_fork_visibility(&self, runtime: &Arc<SessionRuntime>, plan: &mut ChildPlan) {
        plan.visible_tools = runtime
            .lead_agent()
            .as_ref()
            .and_then(|agent| rb_agent::agents::spawn::intersect_tool_visibility(None, agent))
            .map(|mut names| {
                if plan.output_schema.is_some() {
                    names.push(rb_agent::agents::spawn::SUBMIT_RESULT_TOOL_NAME.to_string());
                }
                names
            });
    }

    /// The backend a spawn runs on: the one the call named, else the agent's
    /// own, else the default the scripts set, else the host's or this
    /// engine's.
    fn choose_backend(
        self: &Arc<Self>,
        runtime: &SessionRuntime,
        named: Option<&str>,
        agent: Option<&str>,
    ) -> Result<Arc<dyn SpawnBackend>> {
        match runtime
            .host
            .spawn_backends()
            .choose(named, agent)
            .map_err(|e| anyhow!("{e}"))?
        {
            crate::script::api::spawn::Chosen::Lua(backend) => Ok(backend),
            crate::script::api::spawn::Chosen::InProcess => Ok(self.spawn_backend()),
        }
    }

    /// The backend children run on when no script chose: the host's, or this
    /// engine.
    fn spawn_backend(self: &Arc<Self>) -> Arc<dyn SpawnBackend> {
        self.spawns.backend().unwrap_or_else(|| {
            Arc::new(InProcessBackend {
                engine: crate::engine_ref::WeakEngine::new(self),
            })
        })
    }

    /// Run `plan` to its end on the backend and record how it ended. The
    /// parent's clients hear `ChildSpawned` and `ChildFinished` around it,
    /// and the parent's hooks `agent.finish`. A run dropped half way (its
    /// waiter abandoned) is cancelled and still recorded.
    pub(crate) async fn run_child(
        self: Arc<Self>,
        plan: ChildPlan,
        prepared: PreparedRun,
        cancel: CancellationToken,
        background: bool,
    ) -> RunOutcome {
        let PreparedRun {
            backend,
            resume,
            slot,
        } = prepared;
        let parent_id = plan.lineage.parent_session_id.clone();
        let root_id = plan.lineage.root_session_id.clone();
        let id = plan.child_session_id.clone();
        let agent = plan.agent.name.clone();
        let focus = plan.focus.clone();
        // What the payload says when the child's saved provider and model
        // are gone and the run had to pick others.
        let (saved_record, noted_model, saved_alias, claim) = match resume {
            Some(start) => {
                // A resume claimed the child's session in `prepare_resume`:
                // the claim it holds travels into the run.
                let alias = start.saved_alias();
                (Some(start.record), start.noted_model, alias, start.claim)
            }
            None => {
                // A fresh run claims its new session here, so every run
                // holds its child's session until the teardown that forgets
                // it has finished.
                (None, None, String::new(), self.spawns.claim_child_run(&id))
            }
        };
        // The alias a background run was registered or reopened under; a
        // foreground run enters the table here.
        let facts = service::RunPlanFacts::of(&plan);
        let alias = if background {
            self.spawns
                .view(&id)
                .map(|view| view.alias)
                .unwrap_or_default()
        } else if saved_record.is_some() {
            // Same id and alias as the first run, fresh token, unreported.
            self.spawns.reopen(
                &id,
                &parent_id,
                &root_id,
                &agent,
                &focus,
                &saved_alias,
                false,
                cancel.clone(),
                facts,
            )
        } else {
            self.spawns.register(
                &id,
                &parent_id,
                &root_id,
                &agent,
                &focus,
                false,
                cancel.clone(),
                facts,
            )
        };
        drop(slot);
        if !background {
            self.spawns
                .set_model(&id, &format!("{}/{}", plan.provider, plan.model));
        }
        let mut guard = RunGuard {
            engine: self.clone(),
            id: id.clone(),
            parent_id: parent_id.clone(),
            agent: agent.clone(),
            focus: focus.clone(),
            cancel: cancel.clone(),
            armed: true,
        };
        if let Some(bus) = self.get_bus(&parent_id).await {
            bus.send(ServerEvent::ChildSpawned {
                parent_session_id: parent_id.clone(),
                child_session_id: id.clone(),
                agent: agent.clone(),
                focus: Some(focus.clone()),
                parent_tool_use_id: plan.parent_tool_use_id.clone(),
                surface: plan.surface,
            });
        }
        self.push_roster(&parent_id).await;

        // The schema the child's result must follow, kept for judging what
        // an external backend hands back, and the isolated workspace its
        // changes are read from, kept for the run's end.
        let output_schema = plan.output_schema.clone();
        let worktree = plan.worktree.clone();
        let started = match saved_record {
            // Another turn of a finished child: its saved session is the
            // one this daemon runs, so the resume bypasses the backend the
            // agent would choose and the in-process backend behind it. The
            // claim goes with it: a backend that fails before it built a
            // session drops it, and one that built a session holds it until
            // that session is torn down.
            Some(record) => backend.resume(plan, *record, claim, cancel.clone()).await,
            None => backend.start(plan, claim, cancel.clone()).await,
        };
        let mut outcome = match started {
            Ok(run) => run.wait().await,
            Err(e) => {
                // A child that never started left no session behind, so its
                // copy is nothing but disk and cap count: it goes now. One
                // that saved its session keeps the copy — the session owns
                // it, and deleting the session takes it.
                if worktree.is_some() && self.store.session_dir(&id).is_none() {
                    tracing::warn!(child = %id, "remove the copy of a child that never started");
                    self.remove_child_worktree(&id).await;
                }
                ChildOutcome {
                    status: AgentNoticeStatus::Failed,
                    output: format!("the child agent could not start: {e:#}"),
                    result: None,
                    usage: Default::default(),
                }
            }
        };
        // An external backend's result is judged the way the tool judges one
        // in the child: against the schema, with the same size cap. One that
        // does not follow it fails the run rather than handing the parent a
        // value it did not ask for.
        if let (Some(schema), Some(result)) = (&output_schema, &outcome.result) {
            let mut result = result.clone();
            rb_tools::schema_check::normalize_input(schema, &mut result);
            match rb_agent::agents::check_result(schema, &result) {
                Ok(()) => outcome.result = Some(result),
                Err(reason) => {
                    tracing::warn!(
                        child_id = %id, agent = %agent, %reason,
                        "a spawn backend returned a result the schema refuses"
                    );
                    outcome.status = AgentNoticeStatus::Failed;
                    outcome.result = None;
                    outcome.output.push_str(&format!(
                        "\n\n(the recorded result does not follow the schema: {reason})"
                    ));
                }
            }
        }
        // A resume whose saved provider and model are gone says which it ran
        // on instead, so the parent knows why the run is not where it left it.
        if let Some(model) = noted_model {
            outcome.output.push_str(&format!(
                "\n\n(resumed on {model}: the provider and model of its first run are no \
                 longer available)"
            ));
        }
        // An isolated child's changes are read from its own copy against the
        // base commit it started from. They are reported, never applied;
        // a diff that cannot be taken says so instead of failing the run,
        // whose work is done.
        let changes = match worktree.as_ref() {
            Some(worktree) => match self.checkout_diff(worktree).await {
                Ok(diff) => Some(self.worktree_changes_value(worktree, diff)),
                Err(reason) => {
                    outcome.output.push_str(&format!(
                        "\n\n(its workspace changes could not be read: {reason})"
                    ));
                    worktree.project.as_ref().map(|project| {
                        serde_json::json!({
                            "workspace": worktree.dir,
                            "branch": project.branch,
                            "base_commit": worktree.base_commit,
                            "unavailable": true,
                            "applied": false,
                        })
                    })
                }
            },
            None => None,
        };
        guard.armed = false;
        let recorded = self
            .spawns
            .finish(
                &id,
                outcome.status,
                outcome.output.clone(),
                outcome.result.clone(),
                changes.clone(),
                outcome.usage.clone(),
            )
            .unwrap_or_else(|| RunOutcome {
                status: outcome.status,
                agent: agent.clone(),
                output: outcome.output.clone(),
                elapsed: Default::default(),
                alias: alias.clone(),
                usage: (outcome.usage.total_tokens() > 0).then_some(outcome.usage.clone()),
                result: outcome.result.clone(),
                changes: changes.clone(),
            });

        if let Some(runtime) = self.get_runtime(&parent_id).await {
            runtime
                .hooks
                .agent_finish(&AgentFinishCtx {
                    session_id: parent_id.clone(),
                    agent: agent.clone(),
                    child_session_id: id.clone(),
                    status: match outcome.status {
                        AgentNoticeStatus::Completed => AgentStatus::Ok,
                        AgentNoticeStatus::Failed => AgentStatus::Error,
                        AgentNoticeStatus::Cancelled => AgentStatus::Cancelled,
                    },
                    text: crate::hooks::clip_text(&outcome.output, 8 * 1024),
                    result: outcome.result.clone(),
                    changes: changes.clone(),
                    usage: outcome.usage.clone(),
                })
                .await;
        }
        announce_finished(&self, &parent_id, &id, &agent, &focus, recorded.status).await;
        recorded
    }

    /// Whether `id` at run `generation` names a background child whose end
    /// the model has not heard of: its notice may still be delivered.
    /// Taking it means it is. A run of another generation never claims this
    /// one's report.
    pub(crate) fn claim_agent_notice(&self, id: &str, generation: u64) -> bool {
        self.spawns.claim_report_of(id, generation)
    }
}

impl Engine {
    /// Send the roster of `session_id`, a session that has children, to its
    /// clients. A child agent's session also sends its top-level session the
    /// whole roster below that one, so a client of the top-level session
    /// hears of a grandchild: the tree it keeps holds every depth.
    pub(crate) async fn push_roster(&self, session_id: &str) {
        if let Some(bus) = self.get_bus(session_id).await {
            bus.send(ServerEvent::RunList {
                runs: self.spawns.roster_of(session_id),
            });
        }
        let root = self
            .get_runtime(session_id)
            .await
            .and_then(|runtime| runtime.ancestor_ids.last().cloned());
        if let Some(root) = root
            && let Some(bus) = self.get_bus(&root).await
        {
            bus.send(ServerEvent::RunList {
                runs: self.spawns.roster_of(&root),
            });
        }
    }
}

/// Tell the parent's clients a child ended.
async fn announce_finished(
    engine: &Engine,
    parent_id: &str,
    id: &str,
    agent: &str,
    focus: &str,
    status: AgentNoticeStatus,
) {
    if let Some(bus) = engine.get_bus(parent_id).await {
        bus.send(ServerEvent::ChildFinished {
            parent_session_id: parent_id.to_string(),
            child_session_id: id.to_string(),
            agent: agent.to_string(),
            focus: Some(focus.to_string()),
            is_error: status != AgentNoticeStatus::Completed,
            status: Some(status),
        });
    }
    engine.push_roster(parent_id).await;
}

/// What a resume of a finished child asks for.
pub(crate) struct ResumeAsk {
    /// The child: its session id, or the alias its parent addresses it by.
    pub name: String,
    /// The message the child runs on, appended to its history.
    pub task: String,
    /// The agent to run it as: the first run's, unless given.
    pub agent: Option<String>,
    /// The previous run's effort stands unless the caller changes it.
    pub effort: Option<rb_schema::model::ReasoningEffort>,
    /// The schema its recorded result must follow: the first run's, unless
    /// given.
    pub output_schema: Option<serde_json::Value>,
    /// The directories besides its cwd the child may use for this run: the
    /// parent's authority as it stands now, the way a fresh spawn takes it.
    /// What the child's own record saved — the roots its last run's
    /// approvals added — does not carry into the next run.
    pub workspace_roots: Vec<rb_schema::session::WorkspaceRoot>,
    /// The write refusal zones the parent holds, which the resumed child
    /// keeps: isolation carries down whatever agent runs it.
    pub write_refusals: rb_tools::scope::WriteRefusals,
    /// Refuse a child the owner stopped through a client. Every resume a
    /// model asks for sets it: the owner's stop is not the model's to undo.
    /// The owner's own resume over IPC does not.
    pub refuse_owner_stopped: bool,
}

/// A resume in flight: the child's saved record, what its payload says
/// when the provider and model its first run used are gone, and the claim
/// of the child's session this run holds until its session is gone again.
pub(crate) struct ResumeStart {
    pub record: Box<rb_agent::session::SessionRecord>,
    pub noted_model: Option<String>,
    pub claim: rb_script::spawn::SpawnClaim,
}

impl ResumeStart {
    /// The alias the first run had, which the reopened run keeps.
    fn saved_alias(&self) -> String {
        self.record
            .spawn
            .as_ref()
            .map(|spawn| spawn.alias.clone())
            .unwrap_or_default()
    }
}

/// Why a start at the tree's live-children cap is refused, for a fresh spawn
/// and a resume alike.
fn live_cap_refusal(live: usize, max_live: usize) -> String {
    let (child, verb) = if live == 1 {
        ("child", "is")
    } else {
        ("children", "are")
    };
    format!(
        "too many live child agents: {live} {child} of this session's \
         tree {verb} still running or starting, at the rb.opt.spawn.max_live limit \
         of {max_live}. Wait for one to end with wait or stop one \
         with spawn_cancel before starting another."
    )
}

/// A child does not run a mode whose reviewer names no provider or model:
/// its agent or its request may name one (`auto` under a `dangerous`
/// parent), and it runs in `regular` instead.
fn reviewed_mode(runtime: &SessionRuntime, plan: &mut ChildPlan) {
    use crate::session_runtime::UNREVIEWED_FALLBACK;
    if !runtime.engine.reviewer_missing(&plan.mode).is_empty()
        && runtime.engine.has_mode(UNREVIEWED_FALLBACK)
    {
        plan.mode = UNREVIEWED_FALLBACK.to_string();
    }
}

/// Give `plan` the write refusal zones `runtime`'s session works under, so a
/// child of an isolated child — spawned by a Lua tool, a hook or a team, none
/// of which know the zones themselves — is held to its parent's copy the same
/// way its parent is. The request's own zones stay: the plan holds the union.
fn inherit_write_refusals(runtime: &SessionRuntime, plan: &mut ChildPlan) {
    for zone in &runtime.write_refusals().0 {
        if !plan.write_refusals.0.contains(zone) {
            plan.write_refusals.0.push(zone.clone());
        }
    }
}

/// Records a run whose waiter went away before it ended: the child is
/// cancelled, the run ends as cancelled, and the parent's clients are told,
/// so their count of running children comes back down.
struct RunGuard {
    engine: Arc<Engine>,
    id: String,
    parent_id: String,
    agent: String,
    focus: String,
    cancel: CancellationToken,
    armed: bool,
}

impl Drop for RunGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        self.cancel.cancel();
        self.engine.spawns.finish(
            &self.id,
            AgentNoticeStatus::Cancelled,
            "The child agent was cancelled.".to_string(),
            None,
            None,
            Default::default(),
        );
        let engine = self.engine.clone();
        let (parent_id, id, agent) = (self.parent_id.clone(), self.id.clone(), self.agent.clone());
        let focus = self.focus.clone();
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                announce_finished(
                    &engine,
                    &parent_id,
                    &id,
                    &agent,
                    &focus,
                    AgentNoticeStatus::Cancelled,
                )
                .await;
            });
        }
    }
}
