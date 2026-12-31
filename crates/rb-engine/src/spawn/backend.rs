//! Where a child agent runs. [`SpawnBackend`] is the seam: the default runs
//! the child as a session of this engine, and a host can run it elsewhere
//! (`rustbucket run` in a container, over SSH) through `EngineBuilder::spawn_backend`.

use crate::bus::SessionBus;
use crate::providers::ProviderSlot;
use crate::sessions::Sessions;
use crate::{Engine, SessionRuntime};
use anyhow::{Result, anyhow};
use rb_agent::agents::{ChildPlan, ModeLeniency};
use rb_agent::host::SessionHandle;
use rb_agent::session::SessionRecord;
use rb_agent::turn::{
    EventSink, ModelParams, RunTurnOptions, TurnInput, TurnLimits, TurnMeta, TurnOutcome,
    TurnSetup, run_turn_with_options,
};
use rb_ipc::ServerEvent;
use rb_schema::hook::{
    SessionEndCtx, SessionEndReason, SessionSource, SessionStartCtx, TurnOrigin,
};
use rb_schema::session::SessionOrigin;
use rb_schema::transcript::AgentNoticeStatus;
use rb_schema::transcript::{ContentBlock, Role, TranscriptMessage};
use rb_schema::usage::Usage;
use rb_script::spawn::{ChildOutcome, ChildRun, SpawnBackend};
use rb_tools::Tool;
use rb_tools::permissions::PermissionEngine;
use std::collections::BTreeMap;
use std::sync::Arc;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

/// Lineage is fixed at spawn, but its runtimes are replaced on reload.
/// Snapshot only the registry map, never hold its lock through a tool check.
#[derive(Clone)]
struct LiveAncestors {
    registry: Arc<Sessions>,
    ids: Vec<String>,
}

impl LiveAncestors {
    fn snapshot(&self) -> Option<Vec<Arc<SessionRuntime>>> {
        let map = self.registry.try_runtimes()?;
        self.ids.iter().map(|id| map.get(id).cloned()).collect()
    }

    async fn snapshot_async(&self) -> Option<Vec<Arc<SessionRuntime>>> {
        let map = self.registry.runtimes().await;
        self.ids.iter().map(|id| map.get(id).cloned()).collect()
    }

    /// The child's ancestors as captured at spawn, or `None` once any of
    /// them was replaced or removed. Read from the runtimes themselves: the
    /// registry is never locked, so a spawn or close elsewhere cannot make a
    /// call prepared meanwhile look like a policy change.
    fn held(child: &SessionRuntime) -> Option<&[Arc<SessionRuntime>]> {
        child
            .ancestors
            .iter()
            .all(|ancestor| !ancestor.is_retired())
            .then_some(child.ancestors.as_slice())
    }

    fn key(&self, child: &SessionRuntime) -> String {
        let Some(ancestors) = Self::held(child) else {
            return "unavailable".into();
        };
        std::iter::once(child.mode_now())
            .chain(ancestors.iter().map(|r| r.mode_now()))
            .collect::<Vec<_>>()
            .join("\0")
    }
}

/// Fail closed if an ancestor is gone or the map is temporarily busy.
struct AncestorRepoGuard(LiveAncestors);

impl rb_tools::exec::ExecWrapper for AncestorRepoGuard {
    fn wrap(
        &self,
        spec: rb_tools::exec::ProcessSpec,
    ) -> std::result::Result<rb_tools::exec::ProcessSpec, rb_tools::exec::ExecError> {
        if self.0.snapshot().is_some_and(|ancestors| {
            ancestors
                .iter()
                .all(|r| r.engine.mode_runs_repo_programs(&r.mode_now()))
        }) {
            Ok(spec)
        } else {
            rb_tools::git_guard::RepoProgramsOff.wrap(spec)
        }
    }
}

/// Child policy never overrides any ancestor's current veto. Each engine
/// judges independently, including modes of equal nominal leniency.
struct ChildVetoGate {
    child: Arc<SessionRuntime>,
    ancestors: LiveAncestors,
    /// Implicit reviewer provider/model defaults must mean the same thing.
    same_review_defaults: bool,
}

#[async_trait::async_trait]
impl rb_tools::ToolGate for ChildVetoGate {
    async fn check(
        &self,
        call: &rb_tools::GateCall<'_>,
        ctx: &rb_tools::GateContext<'_>,
    ) -> Result<rb_tools::GateDecision> {
        use rb_tools::{GateContext, GateDecision};
        let child_mode = self.child.mode_now();
        let mut decision = self
            .child
            .engine
            .check(
                call,
                &GateContext {
                    mode: &child_mode,
                    ..*ctx
                },
            )
            .await?;
        let review_config = self.child.engine.auto_review_config(&child_mode);
        let mut reviewable = matches!(&decision, GateDecision::Ask(ask) if ask.eligible_for_auto_review())
            && review_config.is_some()
            && self.child.engine.auto_review_config(ctx.mode) == review_config;
        let Some(ancestors) = self.ancestors.snapshot_async().await else {
            return Ok(GateDecision::Deny {
                reason: "ancestor permission runtime unavailable".into(),
            });
        };
        for ancestor in &ancestors {
            if matches!(decision, GateDecision::Deny { .. }) {
                break;
            }
            let mode = ancestor.mode_now();
            let next = ancestor
                .engine
                .check(
                    call,
                    &GateContext {
                        mode: &mode,
                        ..*ctx
                    },
                )
                .await?;
            if let GateDecision::Ask(ask) = &next {
                // Conjunction, not promotion: one review can discharge only
                // mode-default asks with the same rubric and reviewer. A new
                // runtime may also have a different provider endpoint, so a
                // reload conservatively requires human approval.
                reviewable &= ask.eligible_for_auto_review()
                    && ancestor.engine.auto_review_config(&mode) == review_config
                    && Arc::ptr_eq(&ancestor.host, &self.child.host)
                    && ancestor.engine.mode_runs_repo_programs(&mode)
                        == self.child.engine.mode_runs_repo_programs(&child_mode)
                    && (self.same_review_defaults
                        || review_config
                            .as_ref()
                            .is_some_and(|c| c.provider.is_some() && c.model.is_some()));
            }
            decision = match (decision, next) {
                (_, deny @ GateDecision::Deny { .. }) => deny,
                (GateDecision::Ask(mut child), GateDecision::Ask(parent)) => {
                    if !reviewable {
                        child.origin = rb_tools::AskOrigin::Ancestor;
                    }
                    child.scope.extend(parent.scope);
                    child.settled.extend(parent.settled);
                    child.tool_asked |= parent.tool_asked;
                    child.matched_rules.extend(parent.matched_rules);
                    GateDecision::Ask(child)
                }
                (GateDecision::Ask(ask), _) => GateDecision::Ask(ask),
                (_, GateDecision::Ask(mut ask)) => {
                    ask.origin = rb_tools::AskOrigin::Ancestor;
                    GateDecision::Ask(ask)
                }
                (allow @ GateDecision::Allow { .. }, GateDecision::Allow { .. }) => allow,
                (GateDecision::Deny { .. }, _) => unreachable!(),
            };
        }
        Ok(decision)
    }
}

/// The default backend: the child is a session of this engine, with its own
/// record, bus and runtime, sharing the parent's loaded config.
pub(crate) struct InProcessBackend {
    pub(crate) engine: crate::engine_ref::WeakEngine,
}

#[async_trait::async_trait]
impl SpawnBackend for InProcessBackend {
    fn name(&self) -> &str {
        crate::script::api::spawn::IN_PROCESS
    }

    async fn start(
        &self,
        plan: ChildPlan,
        claim: rb_script::spawn::SpawnClaim,
        cancel: CancellationToken,
    ) -> Result<Box<dyn ChildRun>> {
        let engine = self
            .engine
            .upgrade()
            .ok_or_else(|| anyhow!("the daemon is shutting down"))?;
        let task = engine
            .start_child_session(plan, ChildStart::Fresh, claim, cancel.clone())
            .await?;
        Ok(Box::new(InProcessRun {
            task: Some(task),
            cancel: Some(cancel.drop_guard()),
        }))
    }

    async fn resume(
        &self,
        plan: ChildPlan,
        record: SessionRecord,
        claim: rb_script::spawn::SpawnClaim,
        cancel: CancellationToken,
    ) -> Result<Box<dyn ChildRun>> {
        let engine = self
            .engine
            .upgrade()
            .ok_or_else(|| anyhow!("the daemon is shutting down"))?;
        let task = engine
            .start_child_session(
                plan,
                ChildStart::Resume(Box::new(record)),
                claim,
                cancel.clone(),
            )
            .await?;
        Ok(Box::new(InProcessRun {
            task: Some(task),
            cancel: Some(cancel.drop_guard()),
        }))
    }
}

/// A child running in its own task, so a panic in it cannot take the parent
/// down.
struct InProcessRun {
    task: Option<tokio::task::JoinHandle<ChildOutcome>>,
    /// Cancels the child when the run is dropped unwaited.
    cancel: Option<tokio_util::sync::DropGuard>,
}

#[async_trait::async_trait]
impl ChildRun for InProcessRun {
    async fn wait(mut self: Box<Self>) -> ChildOutcome {
        let task = self.task.take().expect("waited once");
        let outcome = match task.await {
            Ok(outcome) => outcome,
            Err(e) => ChildOutcome {
                status: AgentNoticeStatus::Failed,
                output: format!("the child agent's task failed: {e}"),
                result: None,
                usage: Usage::default(),
            },
        };
        if let Some(guard) = self.cancel.take() {
            guard.disarm();
        }
        outcome
    }
}

/// Removes a child's session from the engine's maps. [`ChildSession::release`]
/// does it in order. Dropped unreleased (an early return, a panic, an
/// aborted task), it does it from a task of its own, so nothing a child
/// registered outlives it. It carries the run's claim of the session
/// ([`rb_script::spawn::SpawnClaim`]) and gives it back only once the
/// session is fully gone, so no run of the child starts over a teardown
/// that is still working — whichever way the run ends.
pub(crate) struct ChildSession {
    engine: Arc<Engine>,
    id: String,
    armed: bool,
    steering: Option<(Arc<crate::child_steering::Mailbox>, SessionHandle)>,
    claim: Option<rb_script::spawn::SpawnClaim>,
}

impl ChildSession {
    fn new(engine: Arc<Engine>, id: &str, claim: rb_script::spawn::SpawnClaim) -> Self {
        Self {
            engine,
            id: id.to_string(),
            armed: true,
            steering: None,
            claim: Some(claim),
        }
    }

    pub(crate) async fn release(mut self) {
        self.armed = false;
        let claim = self.claim.take();
        self.engine.forget_child_session(&self.id).await;
        // The claim of the session goes back once every trace of the run's
        // session is gone.
        drop(claim);
    }
}

impl Drop for ChildSession {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let engine = self.engine.clone();
        let id = std::mem::take(&mut self.id);
        let steering = self.steering.take();
        let claim = self.claim.take();
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                // Keep this run's identity, not a lookup that could close a
                // replacement. Fence its receipts before releasing the log.
                if let Some((mailbox, handle)) = steering
                    && let Err(error) = mailbox.close(&*handle.lock().await).await
                {
                    tracing::warn!(%error, child_id = id, "could not finalize child steering receipts");
                }
                engine.forget_child_session(&id).await;
                drop(claim);
            });
        }
    }
}

/// What a child run starts from: a session of its own, or the saved record
/// of a finished child running another turn in the same session.
pub(crate) enum ChildStart {
    /// Build the child's record here: the task as its first message, or the
    /// parent's transcript when the plan forks.
    Fresh,
    /// Continue the record of the child's earlier run: its history, its
    /// assembled prompt, its images. The plan's task is appended as the
    /// next user message.
    Resume(Box<SessionRecord>),
}

/// The display marker that stands for the messages a resumed child already
/// had: the task a client watches follows it, and `LoadTranscript` pages
/// the real transcript in behind it.
fn resume_marker(count: usize) -> TranscriptMessage {
    TranscriptMessage::system_text(format!(
        "resumed with {count} earlier messages of this child session"
    ))
}

/// What one run of a child session used: its total minus what earlier runs
/// of the same session had already used.
fn usage_since(total: &Usage, before: &Usage) -> Usage {
    let sub_opt = |a: Option<u32>, b: Option<u32>| match (a, b) {
        (Some(a), Some(b)) => Some(a.saturating_sub(b)),
        (a, None) => a,
        (None, _) => None,
    };
    Usage {
        input_tokens: total.input_tokens.saturating_sub(before.input_tokens),
        output_tokens: total.output_tokens.saturating_sub(before.output_tokens),
        cache_creation_tokens: sub_opt(total.cache_creation_tokens, before.cache_creation_tokens),
        cache_creation_estimated: total.cache_creation_estimated,
        cache_read_tokens: sub_opt(total.cache_read_tokens, before.cache_read_tokens),
        reasoning_tokens: sub_opt(total.reasoning_tokens, before.reasoning_tokens),
    }
}

/// The modes `engine` knows, by how permissive each is.
pub(crate) fn mode_leniencies(engine: &PermissionEngine) -> BTreeMap<String, ModeLeniency> {
    use rb_tools::permissions::PermissionEffect;
    engine
        .list_modes()
        .unwrap_or_default()
        .into_iter()
        .map(|mode| {
            let leniency = match mode.default_effect {
                PermissionEffect::Allow => ModeLeniency::Allow,
                PermissionEffect::Deny => ModeLeniency::Deny,
                _ => ModeLeniency::Ask,
            };
            (mode.name, leniency)
        })
        .collect()
}

impl Engine {
    /// Drop a child session from the maps: record, bus, runtime, provider
    /// selection and any approval it left pending. Its log stays on disk.
    pub(crate) async fn forget_child_session(&self, id: &str) {
        // Drain this run's process groups before a resume can reuse its ID
        // or a worktree can be inspected and applied.
        self.teardown_session_jobs(id).await;
        self.spawns.forget_context(id);
        self.sessions.remove_record(id).await;
        self.sessions
            .remove_bus_and(id, |bus| bus.end_observation())
            .await;
        self.forget_plugin_payloads(id);
        self.sessions
            .remove_runtime_and(id, |runtime| runtime.host.forget_session_dirs(id))
            .await;
        self.questions.forget(id);
        self.forget_inbox(id);
        self.providers.forget(id).await;
        self.pending_approvals
            .lock()
            .await
            .retain(|_, pending| pending.session_id != id);
        // The child's log stays, and so does the right to write it: let go.
        self.store.release(id).await;
        self.announce_session_closed(id);
        // The gate the run held is not released here: the run's
        // [`rb_script::spawn::SpawnClaim`] does, when this teardown
        // completes, so a resume can start only once every trace of the
        // run's session is gone.
    }

    /// Register the session of the child `plan` describes and start its turn
    /// in a task of its own. The task removes the session again when the
    /// turn ends, however it ends. `start` says whether the child builds a
    /// session here or continues the saved record of its earlier run.
    async fn start_child_session(
        self: Arc<Self>,
        plan: ChildPlan,
        start: ChildStart,
        claim: rb_script::spawn::SpawnClaim,
        cancel: CancellationToken,
    ) -> Result<tokio::task::JoinHandle<ChildOutcome>> {
        let parent_id = plan.lineage.parent_session_id.clone();
        let parent_runtime = self
            .get_runtime(&parent_id)
            .await
            .ok_or_else(|| anyhow!("parent session {parent_id} has no permission runtime"))?;
        let parent_slot = self.providers.selection(&parent_id).await;
        let provider = self
            .resolve_provider(&parent_slot, &plan.provider, &plan.model)
            .await?;

        let child_id = plan.child_session_id.clone();
        let child_cwd = plan.cwd.to_string_lossy().to_string();
        // What a resume of this child reads back. The run is in the table
        // before the backend starts, so its alias is already assigned.
        let spawn_facts = rb_schema::session::SavedSpawn {
            agent: plan.agent.name.clone(),
            alias: self
                .spawns
                .view(&child_id)
                .map(|view| view.alias)
                .unwrap_or_default(),
            focus: plan.focus.clone(),
            output_schema: plan.output_schema.clone(),
            fork: plan.is_fork(),
            isolation: plan.isolation,
        };
        // What the session had already used when this run began, so a
        // resumed run reports its own usage, not the session's total.
        let usage_before: Option<Usage>;
        let resuming: bool;
        // A fork built here takes its parent's images; a resumed child
        // already holds its own.
        let fresh_fork: bool;
        // The prompt a resumed child's first run assembled, replayed so its
        // next request keeps the cached prefix that run built.
        let resume_prompt: Option<rb_schema::prompt::PromptSnapshot>;
        let observation_seed: Vec<TranscriptMessage>;
        let record =
            match start {
                ChildStart::Fresh => {
                    usage_before = None;
                    resuming = false;
                    resume_prompt = None;
                    let mut record = SessionRecord::new(&plan.provider, &plan.model, &child_cwd);
                    record.id = child_id.clone();
                    record.reasoning_effort = plan.effort;
                    record.workspace_roots = plan.workspace_roots.clone();
                    record.parent_id = Some(parent_id.clone());
                    record.spawn = Some(spawn_facts);
                    // A fork starts from the parent's transcript; the parent's
                    // record is read without its lock, which the turn holding
                    // it leaves free because the transcript is saved before a
                    // tool call runs.
                    let fork_parent_record =
                        if plan.is_fork() {
                            Some(self.store.peek(&parent_id).await.map_err(|e| {
                                anyhow!("reading the parent session for a fork: {e}")
                            })?)
                        } else {
                            None
                        };
                    fresh_fork = fork_parent_record.is_some();
                    if let Some(parent_record) = &fork_parent_record {
                        let messages = super::fork::inherited_messages(
                            parent_record,
                            &plan.task,
                            plan.parent_tool_use_id.as_deref(),
                        )?;
                        // The directive is what a client watches; the inherited
                        // prefix pages in behind the marker that stands for it.
                        let marker = super::fork::inherited_marker(messages.len() - 1);
                        let directive = messages.last().cloned().expect("the directive");
                        observation_seed = vec![marker, directive];
                        // What shaped the parent's requests shapes the fork's
                        // first one, so the prefix replays byte for byte.
                        record.reasoning_effort = parent_record.reasoning_effort.or(plan.effort);
                        record.note_render = parent_record.note_render.clone();
                        record.last_context_tokens = parent_record.last_context_tokens;
                        record.context_breakdown = parent_record.context_breakdown.clone();
                        record.messages = messages;
                    } else {
                        // The task is the child's first message, so the loop has
                        // something to answer.
                        record.messages.push(TranscriptMessage::new(
                            Role::User,
                            vec![ContentBlock::Text {
                                text: plan.task.clone(),
                            }],
                        ));
                        observation_seed = record.messages.clone();
                    }
                    record
                }
                ChildStart::Resume(saved) => {
                    let mut record = *saved;
                    usage_before = Some(record.usage_total.clone());
                    fresh_fork = false;
                    resuming = true;
                    resume_prompt = record.prompt.clone();
                    // The resume runs under the provider and model the parent
                    // resolved for it now, which may differ from the first
                    // run's. Its workspace roots are the parent's current
                    // ones too: what the last run's approvals added to the
                    // child's record is not standing authority.
                    record.provider_name = plan.provider.clone();
                    record.model_name = plan.model.clone();
                    record.reasoning_effort = plan.effort;
                    record.spawn = Some(spawn_facts);
                    record.workspace_roots = plan.workspace_roots.clone();
                    let task = TranscriptMessage::new(
                        Role::User,
                        vec![ContentBlock::Text {
                            text: plan.task.clone(),
                        }],
                    );
                    // The task joins the saved history; the marker stands for
                    // the pages `LoadTranscript` brings in behind it.
                    observation_seed = vec![resume_marker(record.messages.len()), task.clone()];
                    record.messages.push(task);
                    record
                }
            };
        let handle: SessionHandle = Arc::new(Mutex::new(record));

        // From here on everything registered goes when `guard` does,
        // including the claim of this session for the run.
        let mut guard = ChildSession::new(self.clone(), &child_id, claim);
        // The child's turn slot, held from before the session is live until
        // the run ends: input a client sends it (`SubmitInput`) steers or
        // queues behind the running turn as in any session, and `CancelTurn`
        // interrupts that turn. Each turn of the run has a token of its own
        // under the run's, so an interrupt stops one turn and the run's
        // cancel stops them all.
        // The slot frees whenever the run ends, an error before its first
        // turn and a panic included: no message may wait on it.
        let slot = self
            .turn_slots
            .lock()
            .claim(
                &self,
                &child_id,
                crate::turns::SlotKind::Child,
                cancel.child_token(),
                None,
            )
            .ok_or_else(|| anyhow!("agent {child_id} is busy: its turn slot is held"))?;
        self.sessions
            .insert_record(child_id.clone(), handle.clone())
            .await;
        let bus = Arc::new(SessionBus::for_child(
            &child_id,
            plan.parent_tool_use_id.clone(),
        ));
        bus.seed_observation(&observation_seed);
        self.sessions
            .insert_bus(child_id.clone(), bus.clone())
            .await;
        // The child's questions go to its parent's clients.
        self.questions.route_child(&child_id, &parent_id);
        // A fork keeps the images its inherited messages name: the blobs
        // are the bytes its first request reads.
        if fresh_fork {
            let hashes = super::fork::image_hashes(&handle.lock().await.messages);
            if !hashes.is_empty() {
                let from =
                    rb_agent::session::blobs::BlobStore::new(self.store.blob_dir(&parent_id));
                let to = rb_agent::session::blobs::BlobStore::new(self.store.blob_dir(&child_id));
                let moved = tokio::task::spawn_blocking(move || to.import(&from, &hashes)).await;
                if let Ok(Err(e)) | Err(e) = moved.map_err(std::io::Error::other) {
                    tracing::warn!(fork = %child_id, "the fork could not take its parent's images: {e}");
                }
            }
        }
        // Saved before the first turn, so an observer that attaches sees the
        // task at once.
        self.log.save(&*handle.lock().await).await?;
        self.providers
            .select(
                &child_id,
                ProviderSlot {
                    provider: provider.clone(),
                    name: plan.provider.clone(),
                    model: plan.model.clone(),
                },
            )
            .await;
        // The child shares loaded config, not mutable session grants: no Lua VM
        // per spawn. It still gets its own runtime entry, so IPC can list its
        // mode.
        parent_runtime.host.set_session_dirs(
            &child_id,
            crate::workspace::session_dirs(Some(child_cwd.as_str()), &plan.workspace_roots),
        );
        let mut child_runtime = parent_runtime.child(plan.mode.clone());
        // A fork keeps the parent's system prompt: the same assembled bytes,
        // so the child's first request replays the parent's cached prefix.
        if plan.is_fork() && resume_prompt.is_none() {
            child_runtime.system_prompt = parent_runtime.system_prompt.clone();
        }
        // A resumed child replays the prompt its first run assembled, so
        // its next request keeps that run's cached prefix. A saved record
        // without one (nothing assembled) falls back to the fresh build.
        if let Some(snapshot) = resume_prompt {
            child_runtime.system_prompt.resume(snapshot);
        }
        child_runtime.ancestor_ids = std::iter::once(parent_id.clone())
            .chain(parent_runtime.ancestor_ids.iter().cloned())
            .collect();
        child_runtime.ancestors = std::iter::once(parent_runtime.clone())
            .chain(parent_runtime.ancestors.iter().cloned())
            .collect();
        // An isolated child works in its own copy: its parent's real root is
        // a read root for it, and the file tools refuse every write there,
        // whatever the policy or an approval would allow. The zones its
        // parent held come along, so a child of this child cannot write into
        // the real tree its copy came from either. The runtime carries them
        // too, so anything that spawns from the child — a Lua tool, a hook,
        // a team — inherits them instead of starting from none.
        let mut refusals = plan.write_refusals.clone();
        if let Some(worktree) = &plan.worktree
            && !refusals
                .0
                .iter()
                .any(|zone| zone.real_root == worktree.source)
        {
            refusals.0.push(rb_tools::scope::WriteRefusal {
                real_root: worktree.source.clone(),
                workspace: worktree.dir.clone(),
            });
        }
        child_runtime.write_refusals = refusals.clone();
        let runtime = Arc::new(child_runtime);
        self.sessions
            .insert_runtime(child_id.clone(), runtime.clone())
            .await;

        let hooks = parent_runtime.hooks.clone();
        hooks
            .session_start(&SessionStartCtx {
                session_id: child_id.clone(),
                cwd: child_cwd.clone(),
                project_root: crate::hooks::project_root(&plan.cwd),
                provider: plan.provider.clone(),
                model: plan.model.clone(),
                mode: plan.mode.clone(),
                agent: Some(plan.agent.name.clone()),
                parent_session_id: Some(parent_id.clone()),
                source: if resuming {
                    SessionSource::Resume
                } else {
                    SessionSource::Child
                },
            })
            .await;
        {
            let record = handle.lock().await;
            // The message that is new here: the fork's directive, or the
            // task of a child that starts from nothing, or the task a
            // resumed child was given.
            if let Some(message) = record.messages.last().cloned() {
                rb_agent::hooks::notify_added(hooks.as_ref(), &record, &message).await;
            }
        }
        self.announce_session_opened(&child_id, &child_cwd, SessionOrigin::Child);

        let (max_tool_result_chars, reasoning_effort) = self
            .settings
            .read(|s| (s.max_tool_result_chars, s.reasoning_effort))
            .await;
        let max_tool_result_chars = runtime
            .host
            .configured_tool_result_chars(max_tool_result_chars);
        // Resolved for the child's own provider and model, which may differ
        // from the parent's.
        let output_limit = self.output_limit(&plan.provider, &plan.model).await;
        let pricing = self.model_catalog().pricing(&plan.provider, &plan.model);
        // Children compact by the same rules as the lead.
        let compaction = self
            .compaction_settings(&child_id, &plan.provider, &plan.model)
            .await;

        let context = plan.context(mode_leniencies(&runtime.engine));
        self.spawns.set_context(&child_id, context.clone());
        let mut state = self
            .with_host_values(&plan.child_session_id, &runtime)
            .await;
        // A child cannot run repository-defined programs that its parent's
        // current mode has switched off, even if its own mode is unchanged.
        let ancestors = LiveAncestors {
            registry: self.sessions.clone(),
            ids: runtime.ancestor_ids.clone(),
        };
        let exec = self
            .exec
            .clone()
            .with_wrapper(Arc::new(crate::tool_state::LiveRepoGuard {
                mode: runtime.mode_handle(),
                engine: runtime.engine.clone(),
            }));
        let exec = exec.with_wrapper(Arc::new(AncestorRepoGuard(ancestors.clone())));
        let exec = exec.with_wrapper(runtime.host.exec_wrapper());
        state.insert(exec);
        self.reopen_session_jobs(&child_id);
        state.insert(self.jobs_handle(self.store.tool_output_dir(&child_id).join("jobs")));
        state.insert(runtime.engine.read_deny());
        // A child agent uses the MCP servers of the session at the top of
        // its tree.
        let base = self.tools_with_mcp(&context.root_session_id).await;
        // A fork lists the parent's tools, byte for byte, so the tool
        // definitions of its first request keep the parent's cached prefix.
        // Its own context, which the tools it calls read, still says it is
        // a fork.
        let mut tools = match &plan.fork_parent {
            Some(fork_parent) => {
                self.session_tools(fork_parent, &runtime.host, fork_parent.depth == 0, &base)
            }
            None => self.session_tools(&context, &runtime.host, false, &base),
        };
        // A child spawned with a schema hands its result in through
        // `submit_result`: the schema is the tool's input schema, and the
        // run below reads what the child recorded once its turns are over.
        // Registered after the session tools, so it also replaces any tool
        // of the same name a script defined.
        let result_slot = plan.output_schema.as_ref().map(|schema| {
            let slot = super::ResultSlot::new();
            let submit: Arc<dyn Tool> =
                Arc::new(super::SubmitResultTool::new(schema, slot.clone()));
            tools = tools
                .iter()
                .map(|(_, tool)| Arc::clone(tool))
                .chain(std::iter::once(submit))
                .collect();
            slot
        });
        state.insert(context);
        state.insert(super::SessionRoots(plan.workspace_roots.clone()));
        // The write refusals the child's runtime holds, computed before it
        // was shared: the turn's tools read them from this state.
        if !refusals.is_empty() {
            state.insert(refusals);
        }
        state.insert(super::SpawnResultCap(max_tool_result_chars));
        let mut same_review_defaults = true;
        for id in &runtime.ancestor_ids {
            let slot = self.providers.selection(id).await;
            same_review_defaults &= slot.name == plan.provider && slot.model == plan.model;
        }
        let default_limit = self.spawns.options(&parent_runtime.host).max_turns;
        let max_turns = plan
            .agent
            .limits
            .max_turns
            .unwrap_or(default_limit)
            .min(default_limit);
        let setup = TurnSetup {
            provider,
            tools,
            state,
            gate: Arc::new(ChildVetoGate {
                child: runtime.clone(),
                ancestors: ancestors.clone(),
                same_review_defaults,
            }),
            ask: runtime.ask_policy(),
            hooks: runtime.hooks.clone(),
            prompt: runtime.system_prompt.clone(),
            model: ModelParams {
                provider: plan.provider.clone(),
                model: plan.model.clone(),
                output_limit,
                // The child's agent definition, when it names an effort,
                // wins over this config default.
                reasoning_effort,
                effort_policy: self
                    .model_catalog()
                    .effort_policy(&plan.provider, &plan.model),
                pricing,
                images: self.image_policy(&plan.provider, &plan.model),
            },
            mode: plan.mode.clone(),
            live_mode: Some(Arc::new({
                let runtime = runtime.clone();
                let leniencies = mode_leniencies(&runtime.engine);
                move || {
                    let mut strictest = runtime.mode_now();
                    let Some(live) = LiveAncestors::held(&runtime) else {
                        return "unavailable".into();
                    };
                    for ancestor in live {
                        let mode = ancestor.mode_now();
                        if leniencies.get(&mode).copied().unwrap_or(ModeLeniency::Deny)
                            < leniencies
                                .get(&strictest)
                                .copied()
                                .unwrap_or(ModeLeniency::Deny)
                        {
                            strictest = mode;
                        }
                    }
                    strictest
                }
            })),
            live_policy_key: Some(Arc::new({
                let child = runtime.clone();
                move || ancestors.key(&child)
            })),
            // A child has no queue of its own. The owner's steer reaches it
            // through the shared authority snapshot, once delivered.
            live_auth_revision: None,
            cwd: plan.cwd.clone(),
            session_id: child_id.clone(),
            limits: TurnLimits {
                max_turns: Some(max_turns),
            },
            context: Arc::new(crate::compaction::TurnCompaction {
                settings: compaction,
                catalog: self.model_catalog(),
                provider: plan.provider.clone(),
                model: plan.model.clone(),
            }),
            active_agent: match &plan.fork_parent {
                // The fork's requests answer to the same agent the parent's
                // did: the same output limit, temperature and effort.
                Some(fork_parent) => fork_parent.agent.clone(),
                None => Some(plan.agent.clone()),
            },
            cancel: slot.token().clone(),
        };
        let mailbox = self
            .child_mailbox(&child_id, &plan.lineage.parent_session_id, &runtime)
            .await?;
        guard.steering = Some((mailbox.clone(), handle.clone()));
        let queue = self.session_queue(&child_id).await;
        let mut inject = self.inject_options(&runtime.host, &child_id, &plan.provider, &plan.model);
        inject.steer = Some(Arc::new(crate::child_steering::ChildSteers {
            mailbox: mailbox.clone(),
            owner: Arc::new(crate::turns::queue::SteerView {
                session_id: child_id.clone(),
                queue: queue.clone(),
                bus: Some(bus.clone()),
            }),
        }));
        // Observe a restart at the request boundary. Never interrupt the
        // tool batch or tear down a server the child still owns.
        let pause_generation = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let pause_before_request = {
            let engine = self.clone();
            let id = child_id.clone();
            let generation = pause_generation.clone();
            let result = result_slot.clone();
            let input = queue.clone();
            Arc::new(move || {
                if !engine.swap_draining()
                    || !engine.spawns.view(&id).is_some_and(|run| run.background)
                    || input.has_steers()
                    || input.has_queued()
                    || result.as_ref().is_some_and(|slot| slot.recorded())
                {
                    return false;
                }
                let Some(swap) = *engine
                    .swaps
                    .answers_parked
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                else {
                    return false;
                };
                generation.store(swap, std::sync::atomic::Ordering::Release);
                true
            })
        };
        let options = RunTurnOptions {
            pause_before_request: Some(pause_before_request),
            // The mailbox belongs only to this existing child run; the
            // queue is the child session's own.
            inject,
            visible_tools: plan.visible_tools.clone(),
            max_tool_result_chars,
            tool_output_dir: self.store.tool_output_dir(&child_id),
            blob_dir: Some(self.store.blob_dir(&child_id)),
            image_converter: self.image_converter.clone(),
            run_turns: Some(Default::default()),
            auto_budget: Default::default(),
            boundary_stop: Some(self.lifecycle.boundary_stop.clone()),
            request_guard: crate::development::request_guard(&self.lifecycle),
            // A child's turn is not kept going by `turn.complete` hooks: they
            // fire for it, and its parent decides what comes next.
            turn: TurnMeta {
                origin: TurnOrigin::Child,
                max_continuations: 0,
                ..TurnMeta::default()
            },
        };

        let engine = self.clone();
        Ok(tokio::spawn(async move {
            let log = engine.session_log();
            // The child's events go to its own bus, so a client that attaches
            // to the child watches its turn live.
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<ServerEvent>();
            let drain = {
                let bus = bus.clone();
                let engine = engine.clone();
                let child_id = child_id.clone();
                let parent_id = plan.lineage.parent_session_id.clone();
                tokio::spawn(async move {
                    let mut preview = crate::activity::Preview::new(&engine, &child_id);
                    loop {
                        let event = tokio::select! {
                            biased;
                            event = rx.recv() => {
                                let Some(event) = event else { break };
                                preview.observe(&event);
                                event
                            }
                            summary = preview.next() => {
                                let Some(text) = summary else { continue };
                                ServerEvent::AssistantThinkingSummary { text }
                            }
                        };
                        let changed = engine.spawns.observe(&child_id, &event);
                        if matches!(event, ServerEvent::AssistantToolUseStop { .. })
                            && let Some(action) = engine.spawns.last_action(&child_id)
                        {
                            preview.action(action);
                        }
                        bus.send(event);
                        if changed {
                            engine.push_roster(&parent_id).await;
                        }
                    }
                })
            };
            let mut setup = setup;
            let mut input = TurnInput::Continue;
            // Set once the child was told to hand its result in: a schema
            // child that ends a turn without recording one gets exactly one
            // nudge, and a turn that still ends without one fails the run.
            let mut nudged = false;
            let mut slot = Some(slot);
            let result = loop {
                let outcome = run_turn_with_options(
                    &setup,
                    &mut *handle.lock().await,
                    log.as_ref(),
                    tx.clone().into(),
                    input,
                    options.clone(),
                )
                .await;
                let Ok(TurnOutcome::AwaitingApproval { asks, held }) = outcome else {
                    if matches!(&outcome, Ok(TurnOutcome::Completed {
                        stop_reason: rb_providers::StopReason::Other(reason),
                    }) if reason == rb_agent::turn::HANDOFF_STOP)
                    {
                        if pause_generation.load(std::sync::atomic::Ordering::Acquire) != 0 {
                            // Keep the session (including job pipes) alive until
                            // the jobs settle or the owner cancels the swap.
                            tokio::select! {
                                biased;
                                () = setup.cancel.cancelled() => break Ok(TurnOutcome::Cancelled),
                                () = engine.lifecycle.wait_open() => {
                                    pause_generation.store(0, std::sync::atomic::Ordering::Release);
                                    input = TurnInput::Continue;
                                    continue;
                                }
                                () = engine.jobs.wait_session_jobs(&child_id) => {}
                            }
                        }
                        break outcome;
                    }
                    // A limit is terminal even when a schema nudge or a
                    // queued message would otherwise start another turn.
                    if matches!(&outcome, Ok(TurnOutcome::Completed {
                        stop_reason: rb_providers::StopReason::Other(reason),
                    }) if reason == rb_schema::event::FailureKind::MaxTurns.as_str())
                    {
                        // Close admission before draining. Preserve any steer
                        // accepted during the last response for a later resume.
                        drop(slot.take());
                        let mut reason = format!(
                            "max_turns reached ({max_turns}). The {} agent stopped before finishing.",
                            plan.agent.name
                        );
                        let mut waiting = 0;
                        while let Some(item) = queue.claim_next(false) {
                            if let Err(error) =
                                Self::record_child_input(&handle, log.as_ref(), &hooks, &item, &tx)
                                    .await
                            {
                                reason
                                    .push_str(&format!(" Could not save pending input: {error}."));
                                break;
                            }
                            engine.deliver_queued(&child_id, &item, &tx, false).await;
                            waiting += 1;
                        }
                        if waiting > 0 {
                            reason.push_str(&format!(
                                " The transcript includes pending messages ({waiting}) that the child could not act on."
                            ));
                        }
                        let _ = tx.send(ServerEvent::MessageAdded {
                            message: TranscriptMessage::system_text(reason.clone()),
                        });
                        break Err(anyhow!(
                            "{reason} Read agent_transcript for spawn_id {child_id} to inspect progress and errors. \
                             Resume it with a focused task or pass the relevant context to a new child."
                        ));
                    }
                    if !nudged
                        && result_slot.as_ref().is_some_and(|slot| !slot.recorded())
                        && !cancel.is_cancelled()
                        && matches!(outcome, Ok(TurnOutcome::Completed { .. }))
                    {
                        nudged = true;
                        let mut record = handle.lock().await;
                        record.messages.push(TranscriptMessage::user_text(
                            "You have not called submit_result yet. Call it now with the \
                             task's result as one object that matches the schema.",
                        ));
                        if let Err(error) = log.save(&record).await {
                            tracing::warn!(%error, child_id, "could not save the nudge");
                        }
                        drop(record);
                        input = TurnInput::Continue;
                        continue;
                    }
                    // The turn is over. A message waiting in the child's
                    // queue starts its next turn in this run, as a queued
                    // message starts the next turn of any session; with
                    // none, the slot frees and the run ends.
                    let held = slot.take().expect("the run holds its slot between turns");
                    if let Some((next, item)) = engine.next_child_turn(held, &queue, &cancel) {
                        setup.cancel = next.token().clone();
                        slot = Some(next);
                        if let Err(error) =
                            Self::record_child_input(&handle, log.as_ref(), &hooks, &item, &tx)
                                .await
                        {
                            break Err(error);
                        }
                        engine.deliver_queued(&child_id, &item, &tx, true).await;
                        input = TurnInput::Continue;
                        continue;
                    }
                    break outcome;
                };
                engine.spawns.approval_pending(&child_id, true);
                engine.push_roster(&plan.lineage.parent_session_id).await;
                let decision = engine
                    .child_approved_input(&plan, &setup, &handle, asks, held, &tx)
                    .await;
                engine.spawns.approval_pending(&child_id, false);
                engine.push_roster(&plan.lineage.parent_session_id).await;
                match decision {
                    Ok(approved) => input = approved,
                    Err(error) => {
                        let mut record = handle.lock().await;
                        let sink: EventSink = tx.clone().into();
                        for call in rb_agent::session::transcript::open_tool_calls(&record.messages)
                        {
                            if let Err(record_error) = rb_agent::executor::record_tool_result(
                                &mut record,
                                log.as_ref(),
                                &sink,
                                &call.id,
                                &call.name,
                                &call.input,
                                format!("{error:#}"),
                                true,
                                None,
                                Vec::new(),
                                Vec::new(),
                            )
                            .await
                            {
                                tracing::warn!(error = %record_error, child_id, "could not record refused child call");
                                break;
                            }
                        }
                        break Err(error);
                    }
                }
            };
            // Whatever ended the run, no message may wait on its slot now.
            drop(slot);
            if let Err(error) = mailbox.close(&*handle.lock().await).await {
                tracing::warn!(%error, child_id, "could not finalize child steering receipts");
            }
            drop(tx);
            let _ = drain.await;

            let record = handle.lock().await;
            let reply = last_reply(&record);
            // A resumed child reports what this run used, not the session's
            // total across its runs.
            let usage = match &usage_before {
                None => record.usage_total.clone(),
                Some(before) => usage_since(&record.usage_total, before),
            };
            drop(record);
            let recorded = result_slot.as_ref().and_then(|slot| slot.take());
            let swap = pause_generation.load(std::sync::atomic::Ordering::Acquire);
            let paused = swap != 0
                && !cancel.is_cancelled()
                && !setup.cancel.is_cancelled()
                && matches!(&result, Ok(TurnOutcome::Completed {
                    stop_reason: rb_providers::StopReason::Other(reason),
                }) if reason == rb_agent::turn::HANDOFF_STOP);
            let (status, output) = match result {
                _ if paused => {
                    engine.spawns.request_pause(&child_id);
                    (
                        AgentNoticeStatus::Cancelled,
                        "Paused for daemon restart".into(),
                    )
                }
                _ if cancel.is_cancelled() => {
                    (AgentNoticeStatus::Cancelled, cancelled_output(&reply))
                }
                Ok(TurnOutcome::Cancelled) => {
                    (AgentNoticeStatus::Cancelled, cancelled_output(&reply))
                }
                Ok(TurnOutcome::AwaitingApproval { .. }) => {
                    unreachable!("child approvals are settled in the loop")
                }
                // The child was asked for a schema-validated result and never
                // handed one in, even after the nudge: the run failed, and
                // its prose stays as the output.
                Ok(_) if plan.output_schema.is_some() && recorded.is_none() => {
                    (AgentNoticeStatus::Failed, reply)
                }
                Ok(_) => (AgentNoticeStatus::Completed, reply),
                Err(e) => (AgentNoticeStatus::Failed, format!("{e:#}")),
            };
            // The owner's stop is saved when it is asked for. A stop that came
            // before the child had a session on disk is saved here.
            if status == AgentNoticeStatus::Cancelled && !paused {
                engine.persist_owner_stop(&child_id).await;
            }
            hooks
                .session_end(&SessionEndCtx {
                    session_id: child_id.clone(),
                    reason: SessionEndReason::ChildDone,
                })
                .await;
            // The handlers of the child's last events, `session.end` among
            // them, run before the child lets go: one that writes with
            // `root = true` finds the parent, and one that writes to the
            // child finds its entries.
            hooks.settle().await;
            guard.release().await;
            if paused && !cancel.is_cancelled() {
                engine
                    .swaps
                    .paused_children
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(
                        child_id.clone(),
                        (swap, plan.lineage.parent_session_id.clone()),
                    );
            }
            ChildOutcome {
                status,
                output,
                result: recorded,
                usage,
            }
        }))
    }
}

impl Engine {
    /// The slot of the child run's next turn, with a token of its own, and
    /// the message that starts it, when one waits in the child's queue and
    /// the run goes on: it was not cancelled and the daemon does not stop.
    /// With none, the child's turn slot is freed under the same lock, so a
    /// message admitted after is refused rather than left waiting for a
    /// turn nobody starts.
    pub(crate) fn next_child_turn(
        &self,
        mut slot: crate::turns::TurnSlot,
        queue: &crate::turns::queue::SessionQueue,
        cancel: &CancellationToken,
    ) -> Option<(crate::turns::TurnSlot, crate::turns::queue::QueueItem)> {
        let mut slots = self.turn_slots.lock();
        let stopping = cancel.is_cancelled()
            || self.lifecycle.is_draining()
            || self
                .lifecycle
                .boundary_stop
                .load(std::sync::atomic::Ordering::Acquire);
        match (!stopping).then(|| queue.claim_next(false)).flatten() {
            Some(item) => {
                slot.renew_in(&mut slots, cancel.child_token());
                Some((slot, item))
            }
            None => {
                slot.release_in(&mut slots);
                None
            }
        }
    }

    /// Save an accepted message before acknowledging it, including a
    /// steer that arrived just as the model exhausted its turns.
    async fn record_child_input(
        handle: &SessionHandle,
        log: &dyn rb_agent::session::SessionLog,
        hooks: &Arc<dyn rb_agent::hooks::Hooks>,
        item: &crate::turns::queue::QueueItem,
        tx: &tokio::sync::mpsc::UnboundedSender<ServerEvent>,
    ) -> Result<()> {
        let mut record = handle.lock().await;
        if !record.messages.iter().any(|m| m.id == item.message_id) {
            if let Some(text) = &item.owner_text {
                record.owner_inputs.push(rb_schema::session::OwnerInput {
                    message_id: item.message_id.clone(),
                    text: text.clone(),
                });
            }
            let mut message = TranscriptMessage::new(Role::User, item.content.clone());
            message.id = item.message_id.clone();
            record.messages.push(message.clone());
            record.touch();
            log.save(&record).await?;
            let _ = tx.send(ServerEvent::MessageAdded {
                message: message.clone(),
            });
            rb_agent::hooks::notify_added(hooks.as_ref(), &record, &message).await;
        }
        Ok(())
    }
}

/// The text of the child's last reply: what the parent reads.
fn last_reply(record: &SessionRecord) -> String {
    record
        .messages
        .iter()
        .rev()
        .find(|m| matches!(m.role, Role::Assistant))
        .and_then(|m| {
            m.content.iter().find_map(|b| match b {
                ContentBlock::Text { text } => Some(text.clone()),
                _ => None,
            })
        })
        .unwrap_or_default()
}

/// What the parent reads of a child that was stopped: that it was, and what
/// it had said by then.
fn cancelled_output(reply: &str) -> String {
    if reply.trim().is_empty() {
        "The child agent was cancelled before it replied.".to_string()
    } else {
        format!("The child agent was cancelled. Its last reply:\n{reply}")
    }
}

#[cfg(test)]
mod child_session_tests {
    use super::*;
    use crate::testing::{FnProvider, fake_config, test_session, text};
    use std::time::Duration;
    use tokio::sync::Notify;

    #[tokio::test]
    async fn exceptional_child_exit_terminalizes_and_evicts_steering() {
        for panic in [true, false] {
            let (provider, _) = FnProvider::new(|_, _| text("unused"));
            let s = test_session(fake_config(), provider, "dangerous", "").await;
            let parent = s.app.get_runtime(&s.id).await.unwrap();
            let mut runtime = parent.child("dangerous".into());
            runtime.ancestor_ids = vec![s.id.clone()];
            let runtime = Arc::new(runtime);
            let mut record = s.app.get_session(&s.id).await.unwrap().lock().await.clone();
            record.id = uuid::Uuid::new_v4().to_string();
            record.parent_id = Some(s.id.clone());
            let id = record.id.clone();
            s.app.store.save(&record).await.unwrap();
            let handle = Arc::new(Mutex::new(record));
            s.app
                .sessions
                .insert_record(id.clone(), handle.clone())
                .await;
            s.app
                .sessions
                .insert_runtime(id.clone(), runtime.clone())
                .await;
            s.app.spawns.register(
                &id,
                &s.id,
                &s.id,
                "worker",
                "test",
                false,
                CancellationToken::new(),
                Default::default(),
            );
            let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
            let client = s.app.get_bus(&s.id).await.unwrap().attach(tx).client_id;
            let mailbox = s.app.child_mailbox(&id, &s.id, &runtime).await.unwrap();
            s.app
                .child_steer(&s.id, &id, client, "pending".into(), "context".into())
                .await
                .unwrap();
            let weak = Arc::downgrade(&mailbox);
            let mut guard =
                ChildSession::new(s.app.clone(), &id, s.app.spawns.claim_child_run(&id));
            guard.steering = Some((mailbox, handle));
            let ready = Arc::new(Notify::new());
            let entered = ready.clone();
            let task = tokio::spawn(async move {
                let _guard = guard;
                entered.notify_one();
                assert!(!panic, "child panic before normal mailbox close");
                std::future::pending::<()>().await;
            });
            ready.notified().await;
            if !panic {
                task.abort();
            }
            let error = task.await.unwrap_err();
            assert_eq!(error.is_panic(), panic);
            tokio::time::timeout(Duration::from_secs(5), async {
                while weak.upgrade().is_some() || s.app.get_session(&id).await.is_some() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            assert!(s.app.child_mailboxes.lock().await.is_empty());
            // Query the on-disk receipt after cleanup, not the retained mailbox.
            let receipts = s
                .app
                .child_steer(&s.id, &id, client, "pending".into(), "context".into())
                .await
                .unwrap();
            assert!(matches!(
                receipts[0],
                ServerEvent::ChildSteerReceipt {
                    status: rb_ipc::ChildSteerStatus::Cancelled,
                    ..
                }
            ));
            assert!(s.app.store.load(&id).await.unwrap().owner_inputs.is_empty());
        }
    }
}

#[cfg(test)]
mod live_policy_tests {
    use super::*;
    use rb_tools::{GateCall, GateContext, GateDecision, Tool, ToolGate};

    #[tokio::test]
    async fn auto_conjunction_preserves_every_ancestor_checkpoint() {
        use rb_tools::permissions::{PermissionEffect, PermissionRule, RuleMatcher, ToolName};
        let root = Arc::new(
            SessionRuntime::new_unlocked(std::path::Path::new("/nonexistent/init.lua"), None)
                .unwrap(),
        );
        root.set_mode("auto".into()).await;
        {
            let registry = root.host.registry();
            let mut registry = registry.lock().unwrap();
            let mut auto = registry.mode("auto").unwrap().clone();
            auto.auto_review = Some(Default::default());
            registry.register_mode(auto.clone());
            for (name, effect) in [
                ("rule-ask", PermissionEffect::Ask),
                ("rule-deny", PermissionEffect::Deny),
            ] {
                registry.register_rule(PermissionRule {
                    id: name.into(),
                    effect,
                    matcher: RuleMatcher {
                        tool: Some(ToolName::from_str("shell")),
                        ..Default::default()
                    },
                    reason: Some("explicit ancestor checkpoint".into()),
                    enabled: true,
                });
                let mut mode = auto.clone();
                mode.name = name.into();
                mode.rule_ids = vec![name.into()];
                registry.register_mode(mode);
            }
            let mut mode = auto;
            mode.name = "different-review".into();
            mode.auto_review
                .as_mut()
                .unwrap()
                .policy
                .push_str("distinct rubric");
            registry.register_mode(mode);
        }
        // Ancestors held as a spawn holds them.
        let mut parent = root.child("auto".into());
        parent.ancestors = vec![root.clone()];
        let parent = Arc::new(parent);
        let mut child = parent.child("auto".into());
        child.ancestors = vec![parent.clone(), root.clone()];
        let child = Arc::new(child);
        let registry = Arc::new(Sessions::new());
        registry
            .insert_runtime("parent".into(), parent.clone())
            .await;
        registry.insert_runtime("root".into(), root.clone()).await;
        let ancestors = LiveAncestors {
            registry: registry.clone(),
            ids: vec!["parent".into(), "root".into()],
        };
        let mut gate = ChildVetoGate {
            child: child.clone(),
            ancestors: ancestors.clone(),
            same_review_defaults: true,
        };
        let dir = rb_testing::TestDir::new();
        let scope = rb_tools::scope::ScopeRoots::new(&dir, &[], None);
        let tool = rb_tools::shell::ShellTool::new();
        let input = serde_json::json!({"command":"printf done > marker"});
        let call = GateCall {
            name: "shell",
            descriptor: tool.descriptor(),
            input: &input,
        };
        let ctx = GateContext {
            session_id: "child",
            mode: "auto",
            cwd: &dir,
            scope: &scope,
        };
        for mode in [
            "auto",
            "regular",
            "rule-ask",
            "rule-deny",
            "plan",
            "different-review",
        ] {
            root.set_mode(mode.into()).await;
            let decision = gate.check(&call, &ctx).await.unwrap();
            match decision {
                GateDecision::Ask(ask) => {
                    assert_eq!(ask.eligible_for_auto_review(), mode == "auto", "{mode}")
                }
                GateDecision::Deny { .. } => assert!(matches!(mode, "plan" | "rule-deny")),
                other => panic!("unexpected {mode}: {other:?}"),
            }
        }
        root.set_mode("auto".into()).await;
        gate.same_review_defaults = false;
        assert!(
            matches!(gate.check(&call, &ctx).await.unwrap(), GateDecision::Ask(ask) if !ask.eligible_for_auto_review())
        );
        gate.same_review_defaults = true;
        child.set_mode("dangerous".into()).await;
        assert!(
            matches!(gate.check(&call, &ctx).await.unwrap(), GateDecision::Ask(ask) if !ask.eligible_for_auto_review())
        );
        child.set_mode("auto".into()).await;
        let key = ancestors.key(&child);
        let replacement = Arc::new(
            SessionRuntime::new_unlocked(std::path::Path::new("/nonexistent/init.lua"), None)
                .unwrap(),
        );
        replacement.set_mode("auto".into()).await;
        registry.insert_runtime("root".into(), replacement).await;
        assert_ne!(ancestors.key(&child), key);
        assert!(
            matches!(gate.check(&call, &ctx).await.unwrap(), GateDecision::Ask(ask) if !ask.eligible_for_auto_review())
        );
    }

    #[tokio::test]
    async fn root_replacement_and_tightening_veto_running_grandchild() {
        let root = Arc::new(
            SessionRuntime::new_unlocked(std::path::Path::new("/nonexistent/init.lua"), None)
                .expect("runtime"),
        );
        root.set_mode("dangerous".into()).await;
        let mut parent = root.child("dangerous".into());
        parent.ancestors = vec![root.clone()];
        let parent = Arc::new(parent);
        let mut grandchild = parent.child("dangerous".into());
        grandchild.ancestors = vec![parent.clone(), root.clone()];
        let grandchild = Arc::new(grandchild);
        let registry = Arc::new(Sessions::new());
        registry.insert_runtime("root".into(), root.clone()).await;
        registry
            .insert_runtime("parent".into(), parent.clone())
            .await;
        let ancestors = LiveAncestors {
            registry: registry.clone(),
            ids: vec!["parent".into(), "root".into()],
        };
        let gate = ChildVetoGate {
            child: grandchild.clone(),
            ancestors: ancestors.clone(),
            same_review_defaults: true,
        };
        let dir = rb_testing::TestDir::new();
        let scope = rb_tools::scope::ScopeRoots::new(&dir, &[], None);
        let tool = rb_tools::write_file::WriteFileTool::new();
        let input = serde_json::json!({"path":"new.txt", "content":"hello"});
        let call = GateCall {
            name: "write_file",
            descriptor: tool.descriptor(),
            input: &input,
        };
        let ctx = GateContext {
            session_id: "grandchild",
            mode: "dangerous",
            cwd: &dir,
            scope: &scope,
        };
        let key = ancestors.key(&grandchild);
        assert!(matches!(
            gate.check(&call, &ctx).await.unwrap(),
            GateDecision::Allow { .. }
        ));
        root.set_mode("plan".into()).await;
        assert_eq!(parent.mode_now(), "dangerous");
        assert_ne!(ancestors.key(&grandchild), key);
        assert!(matches!(
            gate.check(&call, &ctx).await.unwrap(),
            GateDecision::Deny { .. }
        ));
        // The same ancestor also closes repository programs at process start.
        use rb_tools::exec::{ExecPurpose, ExecWrapper, ProcessSpec};
        let spec = ProcessSpec::new(
            "true",
            &dir,
            ExecPurpose::Tool {
                name: "shell".into(),
            },
        );
        let guard = AncestorRepoGuard(ancestors.clone());
        let wrapped = guard.wrap(spec).unwrap();
        assert!(
            wrapped
                .env
                .set
                .contains_key(std::ffi::OsStr::new("GIT_CONFIG_COUNT"))
        );
        let replacement = Arc::new(
            SessionRuntime::new_unlocked(std::path::Path::new("/nonexistent/init.lua"), None)
                .expect("replacement runtime"),
        );
        replacement.set_mode("dangerous".into()).await;
        root.set_mode("dangerous".into()).await;
        let before_reload = ancestors.key(&grandchild);
        registry
            .insert_runtime("root".into(), replacement.clone())
            .await;
        // Even an unchanged mode must invalidate a held auto-allow: the
        // replacement may have different rules or git policy.
        assert_ne!(ancestors.key(&grandchild), before_reload);
        replacement.set_mode("plan".into()).await;
        assert!(matches!(
            gate.check(&call, &ctx).await.unwrap(),
            GateDecision::Deny { .. }
        ));
        let wrapped = guard
            .wrap(ProcessSpec::new(
                "true",
                &dir,
                ExecPurpose::Tool {
                    name: "shell".into(),
                },
            ))
            .unwrap();
        assert!(
            wrapped
                .env
                .set
                .contains_key(std::ffi::OsStr::new("GIT_CONFIG_COUNT"))
        );
        registry.remove_runtime("root").await;
        assert!(matches!(
            gate.check(&call, &ctx).await.unwrap(),
            GateDecision::Deny { .. }
        ));
        assert_eq!(ancestors.key(&grandchild), "unavailable");
        let wrapped = guard
            .wrap(ProcessSpec::new(
                "true",
                &dir,
                ExecPurpose::Tool {
                    name: "shell".into(),
                },
            ))
            .unwrap();
        assert!(
            wrapped
                .env
                .set
                .contains_key(std::ffi::OsStr::new("GIT_CONFIG_COUNT"))
        );
    }

    async fn parent_and_child() -> (Arc<Sessions>, Arc<SessionRuntime>, Arc<SessionRuntime>) {
        let parent = Arc::new(
            SessionRuntime::new_unlocked(std::path::Path::new("/nonexistent/init.lua"), None)
                .expect("runtime"),
        );
        parent.set_mode("dangerous".into()).await;
        let mut child = parent.child("dangerous".into());
        child.ancestors = vec![parent.clone()];
        let child = Arc::new(child);
        let registry = Arc::new(Sessions::new());
        registry
            .insert_runtime("parent".into(), parent.clone())
            .await;
        (registry, parent, child)
    }

    /// A spawn or close elsewhere holds the runtime registry's write lock
    /// for a moment. The child's key does not read the registry, so a call
    /// prepared in that moment does not look like a policy change.
    #[tokio::test]
    async fn a_childs_policy_key_holds_while_the_registry_is_being_written() {
        let (registry, _parent, child) = parent_and_child().await;
        let ancestors = LiveAncestors {
            registry: registry.clone(),
            ids: vec!["parent".into()],
        };
        let before = ancestors.key(&child);
        assert_ne!(before, "unavailable");
        let _writer = registry.runtimes_write_for_test().await;
        assert_eq!(ancestors.key(&child), before);
    }

    /// An ancestor replaced by a runtime of the same mode still ends the
    /// old child's policy: the key reads unavailable.
    #[tokio::test]
    async fn a_same_mode_replace_of_an_ancestor_makes_the_childs_key_unavailable() {
        let (registry, parent, child) = parent_and_child().await;
        let ancestors = LiveAncestors {
            registry: registry.clone(),
            ids: vec!["parent".into()],
        };
        let before = ancestors.key(&child);
        let successor = Arc::new(
            SessionRuntime::new_unlocked(std::path::Path::new("/nonexistent/init.lua"), None)
                .expect("runtime"),
        );
        successor.set_mode("dangerous".into()).await;
        registry
            .publish_runtime_if("parent", &parent, successor)
            .await
            .expect("replaced");
        assert_ne!(before, "unavailable");
        assert_eq!(ancestors.key(&child), "unavailable");
    }

    #[tokio::test]
    async fn parent_tightening_vetoes_an_existing_childs_next_write() {
        let parent = Arc::new(
            SessionRuntime::new_unlocked(std::path::Path::new("/nonexistent/init.lua"), None)
                .expect("runtime"),
        );
        parent.set_mode("dangerous".into()).await;
        let child = Arc::new(parent.child("dangerous".into()));
        let registry = Arc::new(Sessions::new());
        registry
            .insert_runtime("parent".into(), parent.clone())
            .await;
        let gate = ChildVetoGate {
            child,
            ancestors: LiveAncestors {
                registry,
                ids: vec!["parent".into()],
            },
            same_review_defaults: true,
        };
        let dir = rb_testing::TestDir::new();
        let scope = rb_tools::scope::ScopeRoots::new(&dir, &[], None);
        let tool = rb_tools::write_file::WriteFileTool::new();
        let input = serde_json::json!({"path":"new.txt", "content":"hello"});
        let call = GateCall {
            name: "write_file",
            descriptor: tool.descriptor(),
            input: &input,
        };
        let ctx = GateContext {
            session_id: "child",
            mode: "dangerous",
            cwd: &dir,
            scope: &scope,
        };
        assert!(matches!(
            gate.check(&call, &ctx).await.unwrap(),
            GateDecision::Allow { .. }
        ));
        parent.set_mode("plan".into()).await;
        assert!(matches!(
            gate.check(&call, &ctx).await.unwrap(),
            GateDecision::Deny { .. }
        ));
    }
}
