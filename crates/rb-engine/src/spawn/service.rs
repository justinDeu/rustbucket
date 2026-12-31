//! Child agent runs and the backend that runs them.

use rb_ipc::ServerEvent;
use rb_schema::transcript::AgentNoticeStatus;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use rb_script::spawn::SpawnBackend;

/// Owns every child agent run of the engine, foreground and background:
/// their cancel tokens, how each ended, and who has heard of the end.
///
/// A lead's child has its own token even during a foreground wait. Nested
/// calls and scripts still use the caller's cancel tree. Closing a session
/// cancels every run it started.
pub struct SpawnService {
    /// How many levels below itself a top-level session may start agents.
    max_depth: u8,
    /// The backend set by the host. `None` runs children in the engine.
    backend: Option<Arc<dyn SpawnBackend>>,
    runs: std::sync::Mutex<HashMap<String, Run>>,
    /// Child id to root for launches that passed max_live but have yet
    /// to enter the run table. When holding both, take runs first.
    preparing: std::sync::Mutex<HashMap<String, String>>,
    /// UI history, including foreground runs removed from the tool table.
    roster: std::sync::Mutex<Vec<rb_ipc::RunInfo>>,
    /// Tool calls a running child is still streaming, by (run id, tool use
    /// id): the tool's name and the argument JSON so far, for `last_action`.
    tool_calls: std::sync::Mutex<HashMap<(String, String), (String, String)>>,
    /// Where each running child sits in the agent tree, by session id, for a
    /// script that spawns from a child's callback (`rb.spawn.run`).
    contexts: std::sync::Mutex<HashMap<String, rb_agent::agents::SpawnContext>>,
    /// Every session's news, shared with the engine: a run's end is news
    /// for its parent.
    pub(super) inbox: Arc<crate::turns::Inbox>,
    /// Woken whenever a run ends, for `spawn_cancel`.
    ended: Notify,
    /// Runs a `wait` watches, with how many waits watch each: the roster
    /// keeps their rows.
    pinned: std::sync::Mutex<HashMap<String, usize>>,
    pub(super) messages:
        std::sync::Mutex<HashMap<(String, String), super::messaging::MessageAction>>,
    pub(super) loaded_mailboxes: std::sync::Mutex<std::collections::HashSet<String>>,
    /// Owner-path resumes by `(parent, action_id)`: the child each action id
    /// started, so a retried request reports that run instead of starting
    /// another turn of it. Cleared when the parent closes.
    resume_actions: std::sync::Mutex<HashMap<(String, String), String>>,
    /// Owner-path applies and discards by `(parent, action_id)`: the reply
    /// each action id produced, so a retried request gets that reply instead
    /// of applying twice. `None` while the action's apply still runs.
    /// Cleared when the parent closes — the only time it shrinks: it grows
    /// with every action and a restart forgets it whole, which is benign
    /// because the copy's marker is what really guards a repeat: a retry
    /// after a restart runs the apply again, and every path the earlier one
    /// wrote and the workspace still holds answers `already_applied`.
    apply_actions:
        std::sync::Mutex<HashMap<(String, String), Option<super::apply::AppliedChanges>>>,
    /// Child sessions a run holds: from the moment a run (fresh or resume)
    /// claims one until its session is fully forgotten — past the end the
    /// run table records, through the teardown that drops the record, bus,
    /// runtime, provider and log lock. A resume of a gated child is
    /// refused, so two runs of one child never overlap and none starts
    /// into a teardown still in flight. Each gate carries the token of
    /// the claim that took it, and only that claim's release gives it
    /// back: a gate a session's close cleared and a new claim took again
    /// is not the old claim's to free.
    session_gates: std::sync::Mutex<HashMap<String, u64>>,
    /// The token the next gate is taken with.
    next_gate: std::sync::atomic::AtomicU64,
    /// The last run generation of each child session, so a resume reopens
    /// under the next one even when the run before it left the table.
    run_generations: std::sync::Mutex<HashMap<String, u64>>,
    /// Children the owner stopped through a client, by session id.
    owner_stops: std::sync::Mutex<std::collections::HashSet<String>>,
}

/// Held through registration, including across any async preparation.
pub(super) struct LiveSlot {
    spawns: Arc<SpawnService>,
    id: String,
}

impl Drop for LiveSlot {
    fn drop(&mut self) {
        self.spawns
            .preparing
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.id);
    }
}

/// The spawn facts of a [`ChildPlan`](rb_agent::agents::ChildPlan) a
/// roster row carries for the view: where the child ran, what shape its
/// context had and what it was asked to hand back. Fixed from the first
/// run for a resume.
#[derive(Clone, Debug, Default)]
pub(crate) struct RunPlanFacts {
    /// The isolation label of a child that ran in its own checkout.
    pub isolation: Option<String>,
    /// The run started as a fork of its parent's context.
    pub fork: bool,
    /// The spawn asked the child to record a result following a schema.
    pub schema: bool,
}

impl RunPlanFacts {
    /// The facts of `plan`, as a roster row holds them.
    pub(crate) fn of(plan: &rb_agent::agents::ChildPlan) -> Self {
        Self {
            isolation: plan
                .worktree
                .is_some()
                .then(|| plan.isolation.label().to_owned()),
            fork: plan.fork_parent.is_some(),
            schema: plan.output_schema.is_some(),
        }
    }
}

/// One child agent run. The id is the child's session id.
pub(crate) struct Run {
    pub(crate) parent_session_id: String,
    /// The top-level session of the tree the run belongs to, so live runs
    /// can be counted per tree (`rb.opt.spawn.max_live`) however deep the
    /// run sits and however long its ancestors have ended.
    pub(crate) root_session_id: String,
    pub(crate) agent: String,
    pub(crate) focus: String,
    /// The name the parent addresses the run by, besides its id.
    pub(crate) alias: String,
    /// Keep the result until the parent hears it, even if it interrupts
    /// the foreground wait while finish hooks are still running.
    retain: bool,
    background: bool,
    pub(crate) cancel: CancellationToken,
    pause_requested: bool,
    approval_pending: bool,
    pub(crate) started: Instant,
    /// What the child is doing, as its events say, while it runs.
    pub(crate) activity: Option<String>,
    pub(crate) outcome: Option<RunOutcome>,
    /// Someone told the model how the run ended: its notice, `wait` or
    /// `spawn_cancel`. The first to claim it does.
    pub(crate) reported: bool,
    /// Which run of this child session this one is: 0 for the first, one
    /// more for each resume. The end notice of a run carries its
    /// generation, so a resumed run's notice is its own, not a replay of
    /// the run before it and not dropped as a repeat of it.
    pub(crate) generation: u64,
}

/// How a run ended.
#[derive(Clone, Debug, PartialEq)]
pub struct RunOutcome {
    pub status: AgentNoticeStatus,
    /// The agent definition the child ran as.
    pub agent: String,
    /// The child's last reply, or why it failed or stopped.
    pub output: String,
    pub elapsed: Duration,
    pub alias: String,
    /// What the child's requests used, when anything measured it.
    pub usage: Option<rb_schema::usage::Usage>,
    /// The object the child recorded through `submit_result`, when the spawn
    /// asked for a schema and the child handed one in.
    pub result: Option<serde_json::Value>,
    /// What an isolated child changed in its own workspace copy, when it ran
    /// in one: `{workspace, files, truncated, applied: false}`. Applying the
    /// changes is the parent's decision.
    pub changes: Option<serde_json::Value>,
}

impl RunOutcome {
    pub fn is_error(&self) -> bool {
        self.status != AgentNoticeStatus::Completed
    }

    /// The result payload of a run that ended, as every spawn surface
    /// reports it: [`RunView::payload`] with the child's guarded `output`,
    /// cut so the whole payload stays within `cap` characters. Zero is no
    /// cap.
    pub fn payload(&self, id: &str, cap: usize) -> serde_json::Value {
        let output = rb_agent::inject::guard_child_text(&self.output, "a child agent", None);
        let mut payload = serde_json::json!({
            "spawn_id": id,
            "alias": self.alias,
            "agent": self.agent,
            "status": self.status.label(),
            "is_error": self.is_error(),
            "elapsed_seconds": self.elapsed.as_secs(),
            "output": "",
        });
        if let Some(usage) = &self.usage {
            payload["usage"] = serde_json::json!({
                "input_tokens": usage.input_tokens,
                "output_tokens": usage.output_tokens,
            });
        }
        if let Some(changes) = &self.changes {
            payload["changes"] = changes.clone();
        }
        // The recorded result counts against the same cap: the payload the
        // parent reads stays within it whatever the child handed in.
        if let Some(result) = &self.result {
            payload["result"] = result.clone();
        }
        fit_output(&mut payload, &output, cap);
        payload
    }
}

/// What an apply action id stands at when a request carries it: the first
/// claim, the reply an earlier request already produced, or one still
/// running.
#[derive(Clone, Debug)]
pub(crate) enum AppliedAction {
    First,
    Running,
    Done(super::apply::AppliedChanges),
}

/// A run as `wait`, `spawn_cancel` and `ListRuns` see it.
#[derive(Clone, Debug, PartialEq)]

pub struct RunView {
    pub id: String,
    pub parent_session_id: String,
    pub agent: String,
    pub focus: String,
    pub alias: String,
    pub background: bool,
    /// What the child is doing while it runs, as its events say.
    pub activity: Option<String>,
    /// How long the run has gone on; an ended payload uses the outcome's
    /// frozen elapsed instead.
    pub elapsed_seconds: u64,
    pub outcome: Option<RunOutcome>,
    /// Whether the model has heard how the run ended: its notice, or a tool
    /// result that claimed it. `False` for a run still going.
    pub reported: bool,
}

impl RunView {
    /// The JSON a tool result carries for this run, the same shape for every
    /// spawn surface. A run that is still going says `running`, how long it
    /// has gone on and, when an event said so, what it is doing. A run that
    /// ended adds `is_error`, the child's guarded `output`, cut so the whole
    /// payload stays within `cap` characters (zero is no cap), and its usage
    /// when anything measured it.
    pub fn payload(&self, cap: usize) -> serde_json::Value {
        match &self.outcome {
            None => {
                let mut payload = serde_json::json!({
                    "spawn_id": self.id,
                    "alias": self.alias,
                    "status": "running",
                    "elapsed_seconds": self.elapsed_seconds,
                });
                if let Some(activity) = &self.activity {
                    payload["activity"] = serde_json::json!(activity);
                }
                payload
            }
            Some(outcome) => outcome.payload(&self.id, cap),
        }
    }
}

/// A run that ended and left the run table, as the roster recorded it: what
/// `wait` reports for a foreground child named by id after it finished. The
/// output is the roster's display cut, not the child's full reply.
#[derive(Clone, Debug, PartialEq)]
pub struct EndedRun {
    pub alias: String,
    pub agent: String,
    pub status: &'static str,
    pub is_error: bool,
    pub elapsed_seconds: u64,
    pub output: String,
}

/// Why [`SpawnService::resolve_child`] could not name a run: no run of this
/// parent answers to the name, or one does but another session started it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResolveChildError {
    /// No run or alias of this parent answers to the name.
    Unknown(String),
    /// A run answers to the name, but another session started it.
    Foreign(String),
}

impl std::fmt::Display for ResolveChildError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ResolveChildError::Unknown(name) => write!(f, "unknown spawn_id or alias: {name}"),
            ResolveChildError::Foreign(name) => {
                write!(
                    f,
                    "spawn \"{name}\" is another session's child, not this one's"
                )
            }
        }
    }
}

/// What a cut `output` ends with, so the model knows there is more.
const CUT_NOTE: &str = "\n[cut: the whole reply is in the child's session]";

/// Put `output` in the payload, cut to the room its own framing leaves so
/// the serialized payload stays within `cap` characters and a cut never
/// lands inside the JSON. `cap == 0` is no cap.
fn fit_output(payload: &mut serde_json::Value, output: &str, cap: usize) {
    let json_len = |text: &str| {
        serde_json::to_string(&serde_json::Value::String(text.to_string()))
            .expect("a string serializes")
            .chars()
            .count()
    };
    if cap == 0 {
        payload["output"] = serde_json::Value::String(output.to_string());
        return;
    }
    payload["output"] = serde_json::Value::String(String::new());
    // The serialized payload with an empty output, without the value's own
    // two quote characters: what the rest of the payload always costs.
    let base = payload.to_string().chars().count() - 2;
    let room = cap.saturating_sub(base);
    if json_len(output) <= room {
        payload["output"] = serde_json::Value::String(output.to_string());
        return;
    }
    // A character's JSON encoding can be longer than the character (a
    // newline is two), so shrink the head until the whole payload fits.
    let fit = |count: usize| {
        let head: String = output.chars().take(count).collect();
        format!("{head}{CUT_NOTE}")
    };
    let mut lo = 0usize;
    let mut hi = room
        .saturating_sub(json_len(CUT_NOTE))
        .min(output.chars().count());
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        if json_len(&fit(mid)) <= room {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    payload["output"] = serde_json::Value::String(fit(lo));
}

impl SpawnService {
    pub(crate) fn new(
        max_depth: u8,
        backend: Option<Arc<dyn SpawnBackend>>,
        inbox: Arc<crate::turns::Inbox>,
    ) -> Self {
        Self {
            max_depth,
            backend,
            runs: std::sync::Mutex::new(HashMap::new()),
            preparing: Default::default(),
            roster: std::sync::Mutex::new(Vec::new()),
            tool_calls: std::sync::Mutex::new(HashMap::new()),
            contexts: std::sync::Mutex::new(HashMap::new()),
            inbox,
            ended: Notify::new(),
            pinned: std::sync::Mutex::new(HashMap::new()),
            messages: std::sync::Mutex::new(HashMap::new()),
            owner_stops: Default::default(),
            loaded_mailboxes: std::sync::Mutex::new(std::collections::HashSet::new()),
            resume_actions: std::sync::Mutex::new(HashMap::new()),
            apply_actions: std::sync::Mutex::new(HashMap::new()),
            session_gates: std::sync::Mutex::new(HashMap::new()),
            next_gate: std::sync::atomic::AtomicU64::new(1),
            run_generations: std::sync::Mutex::new(HashMap::new()),
        }
    }

    pub(crate) fn is_live_child(&self, id: &str, parent: &str) -> bool {
        self.runs().get(id).is_some_and(|run| {
            run.parent_session_id == parent && run.outcome.is_none() && !run.cancel.is_cancelled()
        })
    }

    /// Reserve capacity before hooks, fork reads and workspace creation
    /// can yield to a sibling. A dropped or refused launch frees its slot.
    pub(super) fn reserve_live(
        self: &Arc<Self>,
        id: &str,
        root: &str,
        limit: usize,
    ) -> anyhow::Result<Option<LiveSlot>> {
        if limit == 0 {
            return Ok(None);
        }
        let runs = self.runs();
        let mut preparing = self.preparing.lock().unwrap_or_else(|e| e.into_inner());
        // A registered run may still hold its reservation for an instant.
        // Count it once. A resume can also have an old, ended row.
        let live = preparing.values().filter(|r| *r == root).count()
            + runs
                .iter()
                .filter(|(id, run)| {
                    run.root_session_id == root
                        && run.outcome.is_none()
                        && !run.cancel.is_cancelled()
                        && !preparing.contains_key(*id)
                })
                .count();
        anyhow::ensure!(live < limit, super::live_cap_refusal(live, limit));
        preparing.insert(id.to_owned(), root.to_owned());
        Ok(Some(LiveSlot {
            spawns: self.clone(),
            id: id.to_owned(),
        }))
    }

    pub(super) fn runs(&self) -> std::sync::MutexGuard<'_, HashMap<String, Run>> {
        self.runs.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn set_context(&self, id: &str, context: rb_agent::agents::SpawnContext) {
        self.contexts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id.to_string(), context);
    }

    pub(crate) fn context_of(&self, id: &str) -> Option<rb_agent::agents::SpawnContext> {
        self.contexts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(id)
            .cloned()
    }

    pub(crate) fn forget_context(&self, id: &str) {
        self.contexts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(id);
    }

    pub(crate) fn options(&self, host: &crate::script::LuaHost) -> rb_schema::config::SpawnOptions {
        host.configured_spawn(rb_schema::config::SpawnOptions {
            max_depth: self.max_depth as usize,
            ..Default::default()
        })
    }

    pub(crate) fn backend(&self) -> Option<Arc<dyn SpawnBackend>> {
        self.backend.clone()
    }

    /// Put a run in the table and return its alias. It is running until
    /// [`SpawnService::finish`]. `root_session_id` is the top of the run's
    /// tree, recorded so live runs count per tree however the tree changes
    /// shape.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn register(
        &self,
        id: &str,
        parent_session_id: &str,
        root_session_id: &str,
        agent: &str,
        focus: &str,
        background: bool,
        cancel: CancellationToken,
        facts: RunPlanFacts,
    ) -> String {
        let started = Instant::now();
        let mut roster = self.roster.lock().unwrap_or_else(|e| e.into_inner());
        let alias = unique_alias(
            roster
                .iter()
                .filter(|row| row.parent_session_id == parent_session_id)
                .map(|row| row.alias.as_str()),
            focus,
            agent,
        );
        roster.push(rb_ipc::RunInfo {
            run_id: id.to_string(),
            parent_session_id: parent_session_id.to_string(),
            agent: agent.to_string(),
            focus: Some(focus.to_string()),
            status: rb_ipc::AgentRunStatus::Running,
            message: None,
            background,
            started_at: Some(rb_schema::transcript::now_unix()),
            elapsed_ms: Some(0),
            usage: None,
            last_context_tokens: 0,
            reasoning_effort: None,
            context_window: None,
            last_usage: None,
            session_cost: None,
            activity: None,
            model: None,
            last_action: None,
            alias: alias.clone(),
            result: None,
            depth: 0,
            isolation: facts.isolation.clone(),
            fork: facts.fork,
            schema: facts.schema,
            changes: None,
        });
        drop(roster);
        self.runs().insert(
            id.to_string(),
            Run {
                parent_session_id: parent_session_id.to_string(),
                root_session_id: root_session_id.to_string(),
                agent: agent.to_string(),
                focus: focus.to_string(),
                alias: alias.clone(),
                retain: background,
                background,
                cancel,
                started,
                activity: None,
                outcome: None,
                reported: false,
                pause_requested: false,
                approval_pending: false,
                generation: 0,
            },
        );
        alias
    }

    /// Reopen the finished run `id` for another turn in the same child
    /// session: the run table entry is replaced (same id, fresh token,
    /// unreported) under the alias the first run had, and the roster row
    /// goes back to running — re-inserted at the end when the display
    /// history had let it go. Returns the alias the run answers to, which
    /// is a fresh one when another run has taken the saved alias since.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn reopen(
        &self,
        id: &str,
        parent_session_id: &str,
        root_session_id: &str,
        agent: &str,
        focus: &str,
        saved_alias: &str,
        background: bool,
        cancel: CancellationToken,
        facts: RunPlanFacts,
    ) -> String {
        let started = Instant::now();
        let generation = {
            let mut generations = self
                .run_generations
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let next = generations.entry(id.to_string()).or_insert(0);
            *next += 1;
            *next
        };
        let mut roster = self.roster.lock().unwrap_or_else(|e| e.into_inner());
        let alias = if roster
            .iter()
            .any(|row| row.alias == saved_alias && row.run_id != id)
        {
            unique_alias(
                roster
                    .iter()
                    .filter(|row| row.parent_session_id == parent_session_id)
                    .map(|row| row.alias.as_str()),
                focus,
                agent,
            )
        } else {
            saved_alias.to_string()
        };
        let running = rb_ipc::RunInfo {
            run_id: id.to_string(),
            parent_session_id: parent_session_id.to_string(),
            agent: agent.to_string(),
            focus: Some(focus.to_string()),
            status: rb_ipc::AgentRunStatus::Running,
            message: None,
            background,
            started_at: Some(rb_schema::transcript::now_unix()),
            elapsed_ms: Some(0),
            usage: None,
            last_context_tokens: 0,
            reasoning_effort: None,
            context_window: None,
            last_usage: None,
            session_cost: None,
            activity: None,
            model: None,
            last_action: None,
            alias: alias.clone(),
            result: None,
            depth: 0,
            isolation: facts.isolation.clone(),
            fork: facts.fork,
            schema: facts.schema,
            changes: None,
        };
        match roster.iter_mut().find(|row| row.run_id == id) {
            Some(row) => *row = running,
            None => roster.push(running),
        }
        drop(roster);
        self.runs().insert(
            id.to_string(),
            Run {
                parent_session_id: parent_session_id.to_string(),
                root_session_id: root_session_id.to_string(),
                agent: agent.to_string(),
                focus: focus.to_string(),
                alias: alias.clone(),
                retain: background,
                background,
                cancel,
                started,
                activity: None,
                outcome: None,
                reported: false,
                pause_requested: false,
                approval_pending: false,
                generation,
            },
        );
        alias
    }

    /// A lead can release its wait at any point without forfeiting the
    /// result. Update the live view and the UI history together.
    pub(super) fn set_waiting(&self, id: &str, waiting: bool) {
        let mut runs = self.runs();
        if let Some(run) = runs.get_mut(id) {
            run.background = !waiting;
            let mut roster = self.roster.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(row) = roster.iter_mut().find(|row| row.run_id == id) {
                row.background = !waiting;
            }
        }
    }

    /// CancelTurn is a user pause, independent of the owner's run token.
    /// Only suppress a notice if this turn actually ends the run as cancelled.
    pub(crate) fn request_pause(&self, id: &str) {
        if let Some(run) = self.runs().get_mut(id) {
            run.pause_requested = true;
        }
    }

    /// Record how run `id` ended, once. Independent runs keep their full
    /// outcome for the foreground waiter or a later notice and `wait`.
    /// `usage` is what the child's requests used;
    /// a zero total is nothing measured, and the payload omits it. `changes`
    /// is what an isolated child changed in its workspace copy. Returns
    /// the outcome as recorded, with the time the run took, or `None` when
    /// the run is unknown or ended before.
    pub(crate) fn finish(
        &self,
        id: &str,
        status: AgentNoticeStatus,
        output: String,
        result: Option<serde_json::Value>,
        changes: Option<serde_json::Value>,
        usage: rb_schema::usage::Usage,
    ) -> Option<RunOutcome> {
        let (parent, recorded, paused) = {
            let mut runs = self.runs();
            let run = runs.get_mut(id)?;
            if run.outcome.is_some() {
                return None;
            }
            let outcome = RunOutcome {
                status,
                agent: run.agent.clone(),
                output,
                elapsed: run.started.elapsed(),
                alias: run.alias.clone(),
                usage: (usage.total_tokens() > 0).then_some(usage),
                result,
                changes,
            };
            let paused = run.pause_requested
                && status == AgentNoticeStatus::Cancelled
                && !run.cancel.is_cancelled();
            run.reported |= paused;
            run.outcome = Some(outcome.clone());
            run.activity = None;
            let parent = run.parent_session_id.clone();
            if !run.retain {
                runs.remove(id);
            }
            (parent, outcome, paused)
        };
        self.cancel_messages(id);
        self.tool_calls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|(run, _), _| run != id);
        let mut roster = self.roster.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(row) = roster.iter_mut().find(|row| row.run_id == id) {
            row.status = match recorded.status {
                AgentNoticeStatus::Completed => rb_ipc::AgentRunStatus::Succeeded,
                AgentNoticeStatus::Failed => rb_ipc::AgentRunStatus::Failed,
                AgentNoticeStatus::Cancelled => rb_ipc::AgentRunStatus::Cancelled,
            };
            row.message = Some(recorded.output.chars().take(256).collect());
            row.elapsed_ms = Some(elapsed_ms(recorded.elapsed));
            row.activity = paused.then(|| "paused".into());
            row.result = recorded.result.as_ref().and_then(display_result);
            row.changes = recorded.changes.as_ref().and_then(run_changes_of);
        }
        // Keep a bounded display history without evicting a running child,
        // or one a `wait` watches.
        if let Some(owner) = roster
            .iter()
            .find(|row| row.run_id == id)
            .map(|row| row.parent_session_id.clone())
        {
            let pinned = self.pinned.lock().unwrap_or_else(|e| e.into_inner());
            let evictable = |row: &rb_ipc::RunInfo| {
                row.parent_session_id == owner
                    && row.status != rb_ipc::AgentRunStatus::Running
                    && !pinned.contains_key(&row.run_id)
            };
            while roster.iter().filter(|row| evictable(row)).count() > ROSTER_ENDED_KEPT {
                match roster.iter().position(&evictable) {
                    Some(index) => {
                        roster.remove(index);
                    }
                    None => break,
                }
            }
        }
        drop(roster);
        // A parent blocked in `wait` hears of the end here, whatever kind of
        // run it was — after the run table and the roster record it, so the
        // wait reads an end that is recorded already.
        self.inbox.news(&parent);
        self.ended.notify_waiters();
        Some(recorded)
    }

    /// Keep the roster rows of `ids` while the returned guard lives: a
    /// `wait` reads a run that left the table from its row.
    pub(crate) fn pin(self: &Arc<Self>, ids: &[String]) -> Pinned {
        let mut pinned = self.pinned.lock().unwrap_or_else(|e| e.into_inner());
        for id in ids {
            *pinned.entry(id.clone()).or_default() += 1;
        }
        Pinned {
            service: self.clone(),
            ids: ids.to_vec(),
        }
    }

    pub(crate) fn view(&self, id: &str) -> Option<RunView> {
        self.runs().get(id).map(|run| view(id, run))
    }

    /// Whether `id` names a session a parent runs, or has run, as a
    /// child: a run row, or one the display history still shows. This is
    /// the run-table view of what a session record's `parent_id` says —
    /// it answers while a turn holds that record, which is exactly when
    /// a child is mid-run and a top-level session never has a row of its
    /// own.
    pub(crate) fn is_child_session(&self, id: &str) -> bool {
        if self.view(id).is_some() {
            return true;
        }
        self.roster
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(|row| row.run_id == id)
    }

    /// Resolve a spawn id or an alias to the id of a run `session_id`
    /// started. An alias of another parent's child, and a name that is
    /// neither, are errors that say which.
    pub(crate) fn resolve_child(
        &self,
        session_id: &str,
        name: &str,
    ) -> std::result::Result<String, ResolveChildError> {
        let foreign = || ResolveChildError::Foreign(name.to_string());
        {
            let runs = self.runs();
            if let Some(run) = runs.get(name) {
                if run.parent_session_id != session_id {
                    return Err(foreign());
                }
                return Ok(name.to_string());
            }
        }
        // The roster also holds the runs that ended and left the table. The
        // caller's own row wins: two parents may run the same alias at once.
        let roster = self.roster.lock().unwrap_or_else(|e| e.into_inner());
        for row in roster
            .iter()
            .filter(|row| row.parent_session_id == session_id)
        {
            if row.alias == name || row.run_id == name {
                return Ok(row.run_id.clone());
            }
        }
        match roster
            .iter()
            .find(|row| row.alias == name || row.run_id == name)
        {
            Some(_) => Err(foreign()),
            None => Err(ResolveChildError::Unknown(name.to_string())),
        }
    }

    /// Every run `session_id` started, by start time.
    pub(crate) fn runs_of(&self, session_id: &str) -> Vec<RunView> {
        let runs = self.runs();
        let mut mine: Vec<(&String, &Run)> = runs
            .iter()
            .filter(|(_, run)| run.parent_session_id == session_id)
            .collect();
        mine.sort_by_key(|(_, run)| run.started);
        mine.into_iter().map(|(id, run)| view(id, run)).collect()
    }

    /// A bubbled approval goes to the root bus, outside the child's event
    /// stream. Keep this state separate so a late tool label cannot hide it.
    pub(super) fn approval_pending(&self, id: &str, pending: bool) {
        if let Some(run) = self.runs().get_mut(id) {
            run.approval_pending = pending;
        }
    }

    pub(super) fn last_action(&self, id: &str) -> Option<String> {
        self.roster
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .find(|row| row.run_id == id)?
            .last_action
            .clone()
    }

    /// Model labels and shortened tool descriptions are for display only.
    /// Never place them in the activity field the parent's tools return.
    pub(crate) fn observe(&self, id: &str, event: &ServerEvent) -> bool {
        let activity = match event {
            ServerEvent::AssistantMessageStart => Some("responding"),
            ServerEvent::ProviderRetry { .. } => Some("waiting to retry"),
            ServerEvent::AssistantThinkingDelta { .. } => Some("thinking"),
            ServerEvent::AssistantTextDelta { .. } => Some("writing"),
            ServerEvent::AssistantToolUseStart { .. } => Some("preparing tool"),
            ServerEvent::ToolOutputDelta { .. } => Some("tool running"),
            ServerEvent::ToolExecuted { .. } | ServerEvent::ToolError { .. } => {
                Some("tool finished")
            }
            ServerEvent::BatchApprovalRequested { .. } => Some("awaiting approval"),
            _ => None,
        };
        let (usage, context) = match event {
            // The turn loop also emits a zero total when the provider gave
            // no usage. Do not present that as a measured zero-token run.
            ServerEvent::UsageUpdated {
                session_total,
                last_context_tokens,
                ..
            } => (
                (session_total.total_tokens() > 0).then_some(session_total),
                Some(*last_context_tokens),
            ),
            _ => (None, None),
        };
        let action = match event {
            ServerEvent::AssistantThinkingSummary { text } => {
                Some(clip_line(text, MAX_ACTION_CHARS))
            }
            _ => self.track_tool_call(id, event),
        };
        if activity.is_none() && usage.is_none() && context.is_none() && action.is_none() {
            return false;
        }
        let mut runs = self.runs();
        let Some(run) = runs.get_mut(id) else {
            return false;
        };
        if run.outcome.is_some() {
            return false;
        }
        let mut roster = self.roster.lock().unwrap_or_else(|e| e.into_inner());
        let Some(row) = roster.iter_mut().find(|row| row.run_id == id) else {
            return false;
        };
        let changed = activity.is_some_and(|value| row.activity.as_deref() != Some(value))
            || context.is_some_and(|value| row.last_context_tokens != value)
            || usage.is_some_and(|value| row.usage.as_ref() != Some(value))
            || action
                .as_ref()
                .is_some_and(|value| row.last_action.as_ref() != Some(value));
        if changed {
            if let Some(action) = action {
                row.last_action = Some(action);
            }
            if let Some(activity) = activity {
                row.activity = Some(activity.to_string());
                run.activity = Some(activity.to_string());
            }
            if let Some(context) = context {
                row.last_context_tokens = context;
            }
            if let ServerEvent::UsageUpdated {
                turn, session_cost, ..
            } = event
            {
                row.last_usage = Some(turn.clone());
                row.session_cost = *session_cost;
            }
            if let Some(usage) = usage {
                row.usage = Some(usage.clone());
            }
            row.elapsed_ms = Some(elapsed_ms(run.started.elapsed()));
        }
        changed
    }

    /// Record the child's model, `provider/model`, once it is known.
    pub(crate) fn set_model(
        &self,
        id: &str,
        model: &str,
        effort: Option<rb_schema::model::ReasoningEffort>,
        window: Option<u32>,
    ) {
        let mut roster = self.roster.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(row) = roster.iter_mut().find(|row| row.run_id == id) {
            row.model = Some(model.to_string());
            row.reasoning_effort = effort;
            row.context_window = window;
        }
    }

    /// Follow a child's tool calls as their arguments stream. The label is
    /// set when the arguments are complete, which is when the call starts to
    /// run, so each call costs one push.
    fn track_tool_call(&self, id: &str, event: &ServerEvent) -> Option<String> {
        if !matches!(
            event,
            ServerEvent::AssistantToolUseStart { .. }
                | ServerEvent::AssistantToolUseDelta { .. }
                | ServerEvent::AssistantToolUseStop { .. }
        ) {
            return None;
        }
        let mut calls = self.tool_calls.lock().unwrap_or_else(|e| e.into_inner());
        match event {
            ServerEvent::AssistantToolUseStart { id: call, name } => {
                if !self.runs().contains_key(id) {
                    return None;
                }
                calls.insert(
                    (id.to_string(), call.clone()),
                    (name.clone(), String::new()),
                );
                None
            }
            ServerEvent::AssistantToolUseDelta {
                id: call,
                partial_json,
            } => {
                if let Some((_, json)) = calls.get_mut(&(id.to_string(), call.clone()))
                    && json.len() < MAX_TRACKED_ARGS
                {
                    json.push_str(partial_json);
                }
                None
            }
            ServerEvent::AssistantToolUseStop { id: call } => {
                let (name, json) = calls.remove(&(id.to_string(), call.clone()))?;
                let args = serde_json::from_str::<serde_json::Value>(&json)
                    .ok()
                    .or_else(|| lenient_path(&json));
                Some(describe_tool_call(&name, args.as_ref()))
            }
            _ => None,
        }
    }

    pub(crate) fn roster_of(&self, session_id: &str) -> Vec<rb_ipc::RunInfo> {
        let runs = self.runs();
        let roster = self.roster.lock().unwrap_or_else(|e| e.into_inner());
        // The descendants at every depth, one level at a time in roster
        // order: the children of `session_id`, then their children. Depth
        // counts generations below the session the roster was asked for, so
        // a client of a deeper session reads its own children at 0.
        let mut out = Vec::new();
        let mut at = vec![session_id.to_string()];
        let mut depth = 0u32;
        while !at.is_empty() && depth < 64 {
            let mut next = Vec::new();
            for row in roster.iter() {
                if !at.contains(&row.parent_session_id) {
                    continue;
                }
                next.push(row.run_id.clone());
                let mut row = row.clone();
                row.depth = depth;
                if let Some(run) = runs.get(&row.run_id).filter(|run| run.outcome.is_none()) {
                    if run.approval_pending {
                        row.activity = Some("awaiting approval".into());
                    }
                    row.elapsed_ms = Some(elapsed_ms(run.started.elapsed()));
                }
                out.push(row);
            }
            at = next;
            depth += 1;
        }
        out
    }

    /// Settle the roster row's change summary after the parent applied an
    /// isolated child's changes or discarded its copy: an apply marks them
    /// applied, a discard leaves nothing to show. The row keeps its
    /// `isolation`, which says where the child ran, not what stands now.
    pub(crate) fn mark_changes_applied(&self, child_id: &str, discard: bool) {
        let mut roster = self.roster.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(row) = roster.iter_mut().find(|row| row.run_id == child_id) {
            if discard {
                row.changes = None;
            } else if let Some(changes) = row.changes.as_mut() {
                changes.applied = true;
            }
        }
    }

    /// Whether `session_id` has a background run still going.
    pub(crate) fn has_running_background(&self, session_id: &str) -> bool {
        self.runs().values().any(|run| {
            run.background && run.parent_session_id == session_id && run.outcome.is_none()
        })
    }

    /// Take the right to tell the model how run `id` ended. True for the
    /// first caller after the end, false for every later one, and for a run
    /// that has not ended or is unknown.
    pub(crate) fn claim_report(&self, id: &str) -> bool {
        let mut runs = self.runs();
        match runs.get_mut(id) {
            Some(run) if run.outcome.is_some() && !run.reported => {
                run.reported = true;
                true
            }
            _ => false,
        }
    }

    /// [`SpawnService::claim_report`] for one run generation: the end
    /// notice of a run reports that run, not whichever run of the child
    /// sits in the table when the notice is delivered.
    pub(crate) fn claim_report_of(&self, id: &str, generation: u64) -> bool {
        let mut runs = self.runs();
        match runs.get_mut(id) {
            Some(run) if run.outcome.is_some() && !run.reported && run.generation == generation => {
                run.reported = true;
                true
            }
            _ => false,
        }
    }

    /// Whether the end of generation `generation` of run `id` is still the
    /// model's to hear: what [`SpawnService::claim_report_of`] would grant
    /// now. Looking takes nothing.
    pub(crate) fn report_pending(&self, id: &str, generation: u64) -> bool {
        self.runs().get(id).is_some_and(|run| {
            run.outcome.is_some() && !run.reported && run.generation == generation
        })
    }

    /// The run generation `id` is on: 0 for the child's first run, one more
    /// for each resume. Falls back to the last one a run of the child had
    /// once it has left the table.
    pub(crate) fn generation(&self, id: &str) -> u64 {
        if let Some(run) = self.runs().get(id) {
            return run.generation;
        }
        *self
            .run_generations
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(id)
            .unwrap_or(&0)
    }

    /// Stop run `id` of `session_id`. Returns its view, or `None` when the
    /// session started no such run.
    pub(crate) fn cancel(&self, session_id: &str, id: &str) -> Option<RunView> {
        let runs = self.runs();
        let run = runs
            .get(id)
            .filter(|run| run.parent_session_id == session_id)?;
        run.cancel.cancel();
        Some(view(id, run))
    }

    /// Remember that the owner stopped child `id` through a client. Kept
    /// whatever becomes of the run's table entry: closing the parent
    /// removes the entry while the child still winds down.
    pub(crate) fn mark_owner_stopped(&self, id: &str) {
        self.owner_stops
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id.to_string());
    }

    pub(crate) fn owner_stopped(&self, id: &str) -> bool {
        self.owner_stops
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(id)
    }

    pub(crate) fn clear_owner_stopped(&self, id: &str) {
        self.owner_stops
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(id);
    }

    /// Stop every run `session_id` started and forget them. The runs' own
    /// sessions go as each run winds down.
    pub(crate) fn close_session(&self, session_id: &str) {
        self.cancel_messages(session_id);
        self.roster
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|row| row.parent_session_id != session_id);
        self.resume_actions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|(parent, _), _| parent != session_id);
        self.apply_actions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|(parent, _), _| parent != session_id);
        let mut runs = self.runs();
        let gone: Vec<String> = runs
            .iter()
            .filter(|(_, run)| run.parent_session_id == session_id)
            .map(|(id, _)| id.clone())
            .collect();
        runs.retain(|_, run| {
            if run.parent_session_id != session_id {
                return true;
            }
            run.cancel.cancel();
            false
        });
        drop(runs);
        if !gone.is_empty() {
            self.run_generations
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .retain(|id, _| !gone.contains(id));
            // A claim nothing will release must not outlive the session
            // that asked for the run: with the session closed, no teardown
            // is coming for its children.
            self.session_gates
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .retain(|id, _| !gone.contains(id));
        }
    }

    /// Reserve `action_id` for `parent`. The child the action resumes, and
    /// whether this call set it: `false` means an earlier request with the
    /// same action id already reserved it, so this one is a retry — of the
    /// child it names or of another.
    pub(crate) fn claim_resume_action(
        &self,
        parent: &str,
        action_id: &str,
        child: &str,
    ) -> (String, bool) {
        let mut actions = self
            .resume_actions
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let key = (parent.to_string(), action_id.to_string());
        let first = !actions.contains_key(&key);
        let slot = actions.entry(key).or_insert_with(|| child.to_string());
        (slot.clone(), first)
    }

    /// Give up a reservation [`SpawnService::claim_resume_action`] made, when
    /// the resume it stood for was refused.
    pub(crate) fn forget_resume_action(&self, parent: &str, action_id: &str, child: &str) {
        let key = (parent.to_string(), action_id.to_string());
        let mut actions = self
            .resume_actions
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if actions
            .get(&key)
            .is_some_and(|remembered| remembered == child)
        {
            actions.remove(&key);
        }
    }

    /// Reserve `action_id` for an apply or a discard of `parent`. What the
    /// action stands at: the first claim, the reply an earlier request with
    /// the same action id already produced (a retry gets it instead of a
    /// second apply), or the knowledge that one is still running.
    pub(crate) fn claim_apply_action(&self, parent: &str, action_id: &str) -> AppliedAction {
        let mut actions = self.apply_actions.lock().unwrap_or_else(|e| e.into_inner());
        match actions.entry((parent.to_string(), action_id.to_string())) {
            std::collections::hash_map::Entry::Vacant(slot) => {
                slot.insert(None);
                AppliedAction::First
            }
            std::collections::hash_map::Entry::Occupied(slot) => match slot.get() {
                Some(changes) => AppliedAction::Done(changes.clone()),
                None => AppliedAction::Running,
            },
        }
    }

    /// Record the reply an apply made under its action id, so a retry of
    /// the request gets it instead of a second apply.
    pub(crate) fn finish_apply_action(
        &self,
        parent: &str,
        action_id: &str,
        changes: &super::apply::AppliedChanges,
    ) {
        self.apply_actions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry((parent.to_string(), action_id.to_string()))
            .and_modify(|slot| *slot = Some(changes.clone()));
    }

    /// Give up the reservation [`SpawnService::claim_apply_action`] made,
    /// when the apply it stood for was refused: a retry of the request
    /// runs it again.
    pub(crate) fn forget_apply_action(&self, parent: &str, action_id: &str) {
        self.apply_actions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&(parent.to_string(), action_id.to_string()));
    }

    /// Claim the child session `id` for a run, and hand back the claim
    /// that releases it. `None` when a run holds it already — running, or
    /// winding down after its end was recorded — so the caller refuses
    /// instead of racing it. The claim is atomic with the check, and it is
    /// given up when the [`rb_script::spawn::SpawnClaim`] is dropped: the
    /// run carries it until its session is fully forgotten, however the run
    /// ends, fails or is abandoned.
    pub(crate) fn try_claim_child_run(
        self: &Arc<Self>,
        id: &str,
    ) -> Option<rb_script::spawn::SpawnClaim> {
        self.begin_child_run(id, false)
            .map(|token| self.claim_of(id, token))
    }

    /// Claim the child session `id` for a run that cannot be racing
    /// another: a fresh run's session id is new. Same release as
    /// [`SpawnService::try_claim_child_run`].
    pub(crate) fn claim_child_run(self: &Arc<Self>, id: &str) -> rb_script::spawn::SpawnClaim {
        let token = self.begin_child_run(id, true).unwrap_or_default();
        self.claim_of(id, token)
    }

    /// The claim handle for the gate `begin_child_run` just took with
    /// `token`.
    fn claim_of(self: &Arc<Self>, id: &str, token: u64) -> rb_script::spawn::SpawnClaim {
        let (spawns, id) = (Arc::clone(self), id.to_string());
        rb_script::spawn::SpawnClaim::new(move || spawns.end_child_run(&id, token))
    }

    /// Take the child session `id`'s gate, and answer the token it was
    /// taken with. `None` when a run holds it already — running, or
    /// winding down after its end was recorded — so the caller refuses
    /// instead of racing it; `force` takes it all the same, for a fresh
    /// run's new id. The claim pair ([`SpawnService::try_claim_child_run`],
    /// [`SpawnService::claim_child_run`]) builds on this and hands back
    /// the release; nothing else calls it.
    fn begin_child_run(&self, id: &str, force: bool) -> Option<u64> {
        let mut gates = self.session_gates.lock().unwrap_or_else(|e| e.into_inner());
        if !force && gates.contains_key(id) {
            return None;
        }
        let token = self
            .next_gate
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        gates.insert(id.to_string(), token);
        Some(token)
    }

    /// Give up the gate [`SpawnService::begin_child_run`] took with
    /// `token`: what a [`rb_script::spawn::SpawnClaim`] runs when it is
    /// dropped, at the end of the teardown that forgets the run's session,
    /// so no resume starts while an earlier run of the child is still being
    /// taken down. A gate taken again since — a session's close cleared
    /// this one and another claim took the child — carries another token
    /// and is left alone.
    fn end_child_run(&self, id: &str, token: u64) {
        let mut gates = self.session_gates.lock().unwrap_or_else(|e| e.into_inner());
        if gates.get(id) == Some(&token) {
            gates.remove(id);
        }
    }

    /// Whether the child session `id`'s gate is held: a run of the child
    /// is live or still winding down, or an apply or a discard of its
    /// isolated copy is in flight. Work that removes the copy (a session
    /// delete) refuses while it is, instead of racing the work that holds
    /// it.
    pub(crate) fn run_gate_claimed(&self, id: &str) -> bool {
        self.session_gates
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(id)
    }

    /// Wait until every run in `ids` has ended, `timeout` passes or `cancel`
    /// fires. Returns the runs as they stand then. An id the session did
    /// not start comes back as an error.
    pub(crate) async fn wait(
        &self,
        session_id: &str,
        ids: &[String],
        timeout: Duration,
        cancel: Option<&CancellationToken>,
    ) -> std::result::Result<Vec<RunView>, String> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let notified = self.ended.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let views = {
                let runs = self.runs();
                ids.iter()
                    .map(|id| {
                        runs.get(id)
                            .filter(|run| run.parent_session_id == session_id)
                            .map(|run| view(id, run))
                            .ok_or_else(|| format!("unknown spawn_id: {id}"))
                    })
                    .collect::<std::result::Result<Vec<_>, _>>()?
            };
            if views.iter().all(|view| view.outcome.is_some()) {
                return Ok(views);
            }
            let cancelled = async {
                match cancel {
                    Some(token) => token.cancelled().await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                () = &mut notified => {}
                () = tokio::time::sleep_until(deadline) => return Ok(views),
                () = cancelled => return Ok(views),
            }
        }
    }

    /// The ids of the background runs of `session_id` still going.
    pub(crate) fn running_background(&self, session_id: &str) -> Vec<String> {
        self.runs_of(session_id)
            .into_iter()
            .filter(|view| view.background && view.outcome.is_none())
            .map(|view| view.id)
            .collect()
    }

    /// The ids of the background runs of `session_id` a `wait` with no `ids`
    /// watches: every one still going, and every one that ended without its
    /// parent hearing of the end. Those are the race the wait closes at its
    /// door: their end fired before the wait started.
    pub(crate) fn watch_background(&self, session_id: &str) -> Vec<String> {
        self.runs_of(session_id)
            .into_iter()
            .filter(|view| view.background && (view.outcome.is_none() || !view.reported))
            .map(|view| view.id)
            .collect()
    }

    /// A run that ended and left the run table (a foreground run), as its
    /// roster row recorded the end. `None` while the row still says the run
    /// goes, which only the instant between the run leaving the table and
    /// `finish` writing the row can show: the end's event covers that, and
    /// `finish` fires it only once this row is written.
    pub(crate) fn ended_elsewhere(&self, id: &str) -> Option<EndedRun> {
        let roster = self.roster.lock().unwrap_or_else(|e| e.into_inner());
        let row = roster
            .iter()
            .find(|row| row.run_id == id && row.status != rb_ipc::AgentRunStatus::Running)?;
        Some(EndedRun {
            alias: row.alias.clone(),
            agent: row.agent.clone(),
            status: match row.status {
                rb_ipc::AgentRunStatus::Succeeded => "completed",
                rb_ipc::AgentRunStatus::Failed => "failed",
                rb_ipc::AgentRunStatus::Cancelled => "cancelled",
                rb_ipc::AgentRunStatus::Running => unreachable!("filtered above"),
            },
            is_error: row.status == rb_ipc::AgentRunStatus::Failed,
            elapsed_seconds: row.elapsed_ms.unwrap_or(0) / 1000,
            output: row.message.clone().unwrap_or_default(),
        })
    }

    /// The actionable delegation messages still undelivered to `target`, the
    /// sender of each (a run's alias, else its session id) with its
    /// `action_id`. A passive message never waits for anyone.
    pub(crate) fn actionable_messages(&self, target: &str) -> Vec<(String, String)> {
        let actions = self.messages.lock().unwrap_or_else(|e| e.into_inner());
        let mut pending: Vec<(String, String)> = actions
            .values()
            .filter_map(|action| {
                let receipt = action.receipt.lock().unwrap_or_else(|e| e.into_inner());
                (receipt.target_session_id == target
                    && receipt.status == rb_schema::agent_message::AgentMessageStatus::Queued
                    && action.request.delivery
                        != rb_schema::agent_message::AgentMessageDelivery::Passive)
                    .then(|| {
                        (
                            receipt.sender_session_id.clone(),
                            action.request.action_id.clone(),
                        )
                    })
            })
            .collect();
        // Admission takes runs before messages. Release the mailbox and all
        // its receipts before looking up the senders' aliases.
        drop(actions);
        if !pending.is_empty() {
            let runs = self.runs();
            for (sender, _) in &mut pending {
                if let Some(run) = runs.get(sender) {
                    sender.clone_from(&run.alias);
                }
            }
            pending.sort();
        }
        pending
    }
}

/// Ended runs of one parent the roster keeps, besides the pinned ones.
const ROSTER_ENDED_KEPT: usize = 100;

/// The roster rows a `wait` keeps. Dropping it lets them go.
pub(crate) struct Pinned {
    service: Arc<SpawnService>,
    ids: Vec<String>,
}

impl Drop for Pinned {
    fn drop(&mut self) {
        let mut pinned = self
            .service
            .pinned
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for id in &self.ids {
            if let Some(count) = pinned.get_mut(id) {
                *count -= 1;
                if *count == 0 {
                    pinned.remove(id);
                }
            }
        }
    }
}

/// Longest argument JSON kept to describe a tool call.
const MAX_TRACKED_ARGS: usize = 16 * 1024;
/// Longest `last_action`, in characters.
const MAX_ACTION_CHARS: usize = 80;
/// Longest alias, in characters.
const MAX_ALIAS_CHARS: usize = 24;

/// One display line for a tool call: `Read engine.rs`, `Running cargo tests`.
/// Every client of the parent hears it, so it carries what names the action
/// and never what could be a secret: a shell line gives its program and a
/// plain subcommand, a fetch its host, a search no pattern.
fn describe_tool_call(name: &str, args: Option<&serde_json::Value>) -> String {
    let arg = |key: &str| {
        args.and_then(|args| args.get(key))
            .and_then(|value| value.as_str())
            .map(str::trim)
            .filter(|value| !value.is_empty())
    };
    let subject = match name {
        "read_file" => Some((
            "Read",
            arg("path").map(|p| p.rsplit('/').next().unwrap_or(p).to_string()),
        )),
        "write_file" => Some(("Write", arg("path").map(str::to_string))),
        "edit_file" => Some(("Edit", arg("path").map(str::to_string))),
        "shell" => {
            return clip_line(
                &shell_summary(arg("command").unwrap_or_default()),
                MAX_ACTION_CHARS,
            );
        }
        "grep" | "glob" => Some(("Search", arg("path").map(str::to_string))),
        "web_fetch" => Some(("Fetch", arg("url").and_then(url_host))),
        "web_search" => Some(("Web search", None)),
        "spawn" => Some(("Agent", arg("agent").map(str::to_string))),
        _ => None,
    };
    let text = match subject {
        Some((verb, Some(subject))) if !subject.is_empty() => format!("{verb} {subject}"),
        Some((verb, _)) => verb.to_string(),
        None => name.to_string(),
    };
    clip_line(&text, MAX_ACTION_CHARS)
}

/// Describe intent from the executable and known subcommands only. Ignore
/// simple setup steps, without treating text in quoted arguments as a command.
fn shell_summary(command: &str) -> String {
    let mut line = command.trim();
    while let Some(at) = line.find([';', '&', '\n']) {
        let (before, rest) = line.split_at(at);
        if !matches!(
            before.split_whitespace().next(),
            Some("cd" | "pwd" | "ls" | "pushd")
        ) || before.contains(['"', '\'', '\x60', '$', '\\', '|'])
        {
            break;
        }
        let Some(next) = rest
            .strip_prefix("&&")
            .or_else(|| rest.strip_prefix([';', '\n']))
        else {
            break;
        };
        if next.trim().is_empty() {
            break;
        }
        line = next.trim_start();
    }
    let mut words = line.split_whitespace();
    let first = words.next().unwrap_or_default();
    let program = first.rsplit('/').next().unwrap_or_default();
    if first.contains('=')
        || program.is_empty()
        || !program
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'+' | b'-'))
    {
        return "Running a shell command".into();
    }
    let mut sub = words.next().unwrap_or_default();
    if program == "git" && sub == "-C" {
        sub = words.nth(1).unwrap_or_default();
    }
    match (program, sub) {
        ("cd" | "pushd" | "pwd", _) => "Checking the working directory".into(),
        ("ls" | "tree" | "dir", _) => "Listing directory contents".into(),
        ("rg", "--files") | ("find" | "fd", _) => "Locating project files".into(),
        ("rg" | "grep" | "ag", _) => "Searching file contents".into(),
        ("cat" | "head" | "tail" | "sed" | "less" | "bat", _) => "Inspecting file contents".into(),
        ("git", "status") => "Checking working tree status".into(),
        ("git", "diff") => "Reviewing changes".into(),
        ("git", "log" | "show" | "blame") => "Checking commit history".into(),
        ("git", "worktree") => "Managing Git worktrees".into(),
        ("cargo" | "go" | "just" | "npm" | "pnpm" | "yarn" | "bun", "test") => {
            format!("Running {program} tests")
        }
        (
            "cargo" | "go" | "just" | "npm" | "pnpm" | "yarn" | "bun",
            "build" | "check" | "clippy" | "fmt" | "lint",
        ) => format!("Running {program} {sub}"),
        ("npm" | "pnpm" | "yarn" | "bun", "run") => match words.next() {
            Some(task @ ("test" | "build" | "dev" | "lint" | "check")) => {
                format!("Running {program} {task}")
            }
            _ => format!("Running a {program} script"),
        },
        ("curl" | "wget", _) => "Fetching a URL".into(),
        _ => format!("Running {program}"),
    }
}

/// The host of an http(s) URL, without user, port, path or query.
fn url_host(url: &str) -> Option<String> {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))?;
    let authority = rest.split(['/', '?', '#']).next()?;
    let host = authority.rsplit('@').next()?;
    let host = host.split(':').next()?;
    (!host.is_empty()
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-')))
    .then(|| host.to_string())
}

/// The first `path` (or `file_path`) string of argument JSON that may be cut
/// short, as an object `describe_tool_call` reads.
fn lenient_path(json: &str) -> Option<serde_json::Value> {
    for key in ["\"path\"", "\"file_path\""] {
        let Some(at) = json.find(key) else { continue };
        let rest = json[at + key.len()..].trim_start().strip_prefix(':')?;
        let rest = rest.trim_start().strip_prefix('"')?;
        let mut end = None;
        let mut escaped = false;
        for (i, c) in rest.char_indices() {
            match c {
                '\\' if !escaped => escaped = true,
                '"' if !escaped => {
                    end = Some(i);
                    break;
                }
                _ => escaped = false,
            }
        }
        let literal = format!("\"{}\"", &rest[..end?]);
        let value: String = serde_json::from_str(&literal).ok()?;
        return Some(serde_json::json!({ "path": value }));
    }
    None
}

/// `text` on one line: control characters become spaces, runs of white space
/// collapse, and anything past `max` characters becomes an ellipsis.
fn clip_line(text: &str, max: usize) -> String {
    let cleaned = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>();
    let line = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.chars().count() <= max {
        return line;
    }
    let mut clipped: String = line.chars().take(max.saturating_sub(1)).collect();
    clipped.push('…');
    clipped
}

/// The alias for a new run: its focus, else its agent, as lower case
/// `[a-z0-9-]`, with `-2`, `-3` after it when `taken` has the name.
fn unique_alias<'a>(taken: impl Iterator<Item = &'a str>, focus: &str, agent: &str) -> String {
    let taken: std::collections::HashSet<&str> = taken.collect();
    let slug = |text: &str| {
        let mut out = String::new();
        for c in text.chars().flat_map(char::to_lowercase) {
            if c.is_ascii_alphanumeric() {
                out.push(c);
            } else if !out.is_empty() && !out.ends_with('-') {
                out.push('-');
            }
        }
        out
    };
    let mut base = slug(focus);
    if base.is_empty() {
        base = slug(agent);
    }
    if base.is_empty() {
        base = "agent".to_string();
    }
    let fit = |base: &str, suffix: &str| {
        let room = MAX_ALIAS_CHARS - suffix.len();
        let head: String = base.chars().take(room).collect();
        format!("{}{suffix}", head.trim_end_matches('-'))
    };
    let first = fit(&base, "");
    if !taken.contains(first.as_str()) {
        return first;
    }
    (2..)
        .map(|n| fit(&base, &format!("-{n}")))
        .find(|candidate| !taken.contains(candidate.as_str()))
        .expect("an unbounded range has a free alias")
}

fn elapsed_ms(duration: Duration) -> u64 {
    duration.as_millis().min(u128::from(u64::MAX)) as u64
}

/// The recorded result as the roster's display copy: compact JSON, clipped
/// with an ellipsis past 2 KiB. The tool result carries the whole object;
/// this is the `/agents` row's preview of it.
fn display_result(result: &serde_json::Value) -> Option<String> {
    const MAX: usize = 2 * 1024;
    let text = serde_json::to_string(result).ok()?;
    if text.chars().count() <= MAX {
        return Some(text);
    }
    let mut clipped: String = text.chars().take(MAX.saturating_sub(1)).collect();
    clipped.push('…');
    Some(clipped)
}

/// The roster-row summary of the `changes` value a run's end produced
/// (`worktree_changes_value`): the counts, never the file list, because a
/// `RunList` is broadcast and a list can hold thousands.
fn run_changes_of(changes: &serde_json::Value) -> Option<rb_ipc::RunChanges> {
    let files = changes.get("files")?.as_array()?;
    let mut summary = rb_ipc::RunChanges {
        files: u32::try_from(files.len()).unwrap_or(u32::MAX),
        added: 0,
        removed: 0,
        applied: changes
            .get("applied")
            .and_then(|value| value.as_bool())
            .unwrap_or(false),
    };
    for file in files {
        summary.added += file.get("added").and_then(|v| v.as_u64()).unwrap_or(0);
        summary.removed += file.get("removed").and_then(|v| v.as_u64()).unwrap_or(0);
    }
    Some(summary)
}

fn view(id: &str, run: &Run) -> RunView {
    RunView {
        id: id.to_string(),
        parent_session_id: run.parent_session_id.clone(),
        agent: run.agent.clone(),
        focus: run.focus.clone(),
        alias: run.alias.clone(),
        background: run.background,
        activity: run.activity.clone(),
        elapsed_seconds: run.started.elapsed().as_secs(),
        outcome: run.outcome.clone(),
        reported: run.reported,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn service() -> SpawnService {
        SpawnService::new(3, None, Default::default())
    }

    #[test]
    fn run_metrics_are_event_derived_and_frozen_at_completion() {
        let spawns = service();
        spawns.register(
            "c",
            "p",
            "p",
            "review",
            "Review",
            false,
            CancellationToken::new(),
            Default::default(),
        );
        let initial = spawns.roster_of("p").remove(0);
        assert!(initial.started_at.is_some());
        assert!(initial.elapsed_ms.is_some());
        assert!(initial.usage.is_none());
        assert!(initial.activity.is_none());
        assert!(!spawns.observe(
            "c",
            &ServerEvent::UsageUpdated {
                turn: Default::default(),
                session_total: Default::default(),
                last_context_tokens: 0,
                session_cost: None,
                breakdown: None,
                spend: None,
            }
        ));
        assert!(spawns.roster_of("p")[0].usage.is_none());
        assert!(spawns.observe(
            "c",
            &ServerEvent::AssistantThinkingDelta {
                text: "untrusted\u{1b}[2J".into(),
            }
        ));
        assert!(!spawns.observe(
            "c",
            &ServerEvent::AssistantThinkingDelta {
                text: "more text".into(),
            }
        ));
        let usage_event = ServerEvent::UsageUpdated {
            turn: rb_schema::usage::Usage::default(),
            session_total: rb_schema::usage::Usage {
                input_tokens: 100,
                output_tokens: 7,
                ..Default::default()
            },
            last_context_tokens: 42,
            session_cost: None,
            breakdown: None,
            spend: None,
        };
        assert!(spawns.observe("c", &usage_event));
        let active = spawns.roster_of("p").remove(0);
        assert_eq!(active.activity.as_deref(), Some("thinking"));
        assert_eq!(active.usage.as_ref().unwrap().output_tokens, 7);
        assert_eq!(active.last_context_tokens, 42);
        assert!(spawns.roster_of("unrelated").is_empty());
        spawns.finish(
            "c",
            AgentNoticeStatus::Completed,
            "done".into(),
            None,
            None,
            Default::default(),
        );
        let finished = spawns.roster_of("p").remove(0);
        assert_eq!(finished.started_at, initial.started_at);
        assert_eq!(finished.usage, active.usage);
        assert!(finished.activity.is_none());
        assert!(!spawns.observe("c", &usage_event));
        assert_eq!(spawns.roster_of("p")[0].elapsed_ms, finished.elapsed_ms);
    }

    #[test]
    fn alias_follows_two_same_role_runs_through_status_and_roster() {
        let spawns = service();
        for (id, focus) in [("one", "Review auth"), ("two", "Review parser")] {
            spawns.register(
                id,
                "p",
                "p",
                "review",
                focus,
                true,
                CancellationToken::new(),
                Default::default(),
            );
        }
        assert_eq!(
            spawns.view("one").unwrap().payload(0)["alias"],
            "review-auth"
        );
        spawns.finish(
            "one",
            AgentNoticeStatus::Completed,
            "done".into(),
            None,
            None,
            Default::default(),
        );
        spawns.finish(
            "two",
            AgentNoticeStatus::Cancelled,
            "stopped".into(),
            None,
            None,
            Default::default(),
        );
        assert_eq!(
            spawns.view("two").unwrap().payload(0)["alias"],
            "review-parser"
        );
        let roster = spawns.roster_of("p");
        assert_eq!(roster[0].focus.as_deref(), Some("Review auth"));
        assert_eq!(roster[1].focus.as_deref(), Some("Review parser"));
    }

    #[test]
    fn the_result_payload_is_one_shape_and_cuts_its_output_to_fit() {
        let spawns = service();
        spawns.register(
            "one",
            "p",
            "p",
            "review",
            "Review auth",
            true,
            CancellationToken::new(),
            Default::default(),
        );
        let running = spawns.view("one").unwrap().payload(0);
        assert_eq!(
            running,
            serde_json::json!({
                "spawn_id": "one",
                "alias": "review-auth",
                "status": "running",
                "elapsed_seconds": 0,
            }),
            "{running}"
        );
        // The activity the roster heard, when it did, rides along.
        spawns.observe(
            "one",
            &ServerEvent::AssistantToolUseStart {
                id: "call".into(),
                name: "shell".into(),
            },
        );
        let active = spawns.view("one").unwrap().payload(0);
        assert_eq!(active["status"], "running", "{active}");
        assert_eq!(active["activity"], "preparing tool", "{active}");
        // Unknown usage is omitted, measured usage is the two counts.
        spawns.finish(
            "one",
            AgentNoticeStatus::Completed,
            "done".into(),
            None,
            None,
            Default::default(),
        );
        let ended = spawns.view("one").unwrap().payload(0);
        assert_eq!(ended["status"], "completed", "{ended}");
        assert_eq!(ended["is_error"], false, "{ended}");
        assert_eq!(ended["agent"], "review", "{ended}");
        assert_eq!(ended["output"], "done", "{ended}");
        assert_eq!(ended["elapsed_seconds"], 0, "{ended}");
        assert!(ended.get("usage").is_none(), "{ended}");
        assert!(ended.get("activity").is_none(), "{ended}");
        spawns.register(
            "three",
            "p",
            "p",
            "review",
            "Usage",
            true,
            CancellationToken::new(),
            Default::default(),
        );
        spawns.finish(
            "three",
            AgentNoticeStatus::Completed,
            "done".into(),
            None,
            None,
            rb_schema::usage::Usage {
                input_tokens: 100,
                output_tokens: 5,
                ..Default::default()
            },
        );
        let measured = spawns.view("three").unwrap().payload(0);
        assert_eq!(
            measured["usage"],
            serde_json::json!({ "input_tokens": 100, "output_tokens": 5 }),
            "{measured}"
        );

        // A cap cuts the output, never the JSON around it.
        spawns.register(
            "two",
            "p",
            "p",
            "review",
            "Big",
            true,
            CancellationToken::new(),
            Default::default(),
        );
        spawns.finish(
            "two",
            AgentNoticeStatus::Failed,
            "x".repeat(4000),
            None,
            None,
            Default::default(),
        );
        let cut = spawns.view("two").unwrap().payload(200);
        let text = cut.to_string();
        assert!(text.chars().count() <= 200, "{}", text.chars().count());
        let output = cut["output"].as_str().unwrap();
        assert!(output.starts_with("xxxx"), "{output}");
        assert!(output.ends_with(CUT_NOTE.trim()), "{output}");
        assert!(output.chars().count() < 200, "{output}");
    }

    #[test]
    fn an_id_or_alias_resolves_among_the_callers_own_children_only() {
        let spawns = service();
        spawns.register(
            "c1",
            "p",
            "p",
            "explore",
            "Map the parser",
            true,
            CancellationToken::new(),
            Default::default(),
        );
        spawns.register(
            "c2",
            "q",
            "q",
            "explore",
            "Map the parser",
            true,
            CancellationToken::new(),
            Default::default(),
        );
        // A foreground run leaves the table when it ends; its alias stays.
        spawns.register(
            "c3",
            "p",
            "p",
            "review",
            "Check locks",
            false,
            CancellationToken::new(),
            Default::default(),
        );
        spawns.finish(
            "c3",
            AgentNoticeStatus::Completed,
            "done".into(),
            None,
            None,
            Default::default(),
        );
        assert_eq!(spawns.resolve_child("p", "c1").unwrap(), "c1");
        assert_eq!(spawns.resolve_child("p", "map-the-parser").unwrap(), "c1");
        assert_eq!(spawns.resolve_child("p", "check-locks").unwrap(), "c3");
        // Another parent's alias is refused by name, and so is a stranger.
        assert_eq!(
            spawns.resolve_child("p", "c2"),
            Err(ResolveChildError::Foreign("c2".to_string()))
        );
        assert_eq!(
            spawns.resolve_child("p", "map-the-parser-2"),
            Err(ResolveChildError::Unknown("map-the-parser-2".to_string()))
        );
        // The same alias under another parent belongs to that one.
        assert_eq!(spawns.resolve_child("q", "map-the-parser").unwrap(), "c2");
    }

    #[test]
    fn roster_bounds_finished_history_without_evicting_live_runs() {
        let spawns = service();
        spawns.register(
            "live",
            "p",
            "p",
            "explore",
            "Explore task",
            true,
            CancellationToken::new(),
            Default::default(),
        );
        for i in 0..102 {
            let id = format!("finished-{i}");
            spawns.register(
                &id,
                "p",
                "p",
                "explore",
                "Explore task",
                false,
                CancellationToken::new(),
                Default::default(),
            );
            spawns.finish(
                &id,
                AgentNoticeStatus::Completed,
                "done".into(),
                None,
                None,
                Default::default(),
            );
        }
        let roster = spawns.roster_of("p");
        assert_eq!(roster.len(), 101);
        assert_eq!(roster[0].run_id, "live");
        assert_eq!(roster[1].run_id, "finished-2");
    }

    /// A run a `wait` watches keeps its roster row however many others end:
    /// the wait reads a run that left the table from that row.
    #[test]
    fn a_watched_run_keeps_its_roster_row() {
        let spawns = Arc::new(service());
        let run = |id: &str| {
            spawns.register(
                id,
                "p",
                "p",
                "explore",
                "Explore task",
                false,
                CancellationToken::new(),
                Default::default(),
            );
            spawns.finish(
                id,
                AgentNoticeStatus::Completed,
                "done".into(),
                None,
                None,
                Default::default(),
            );
        };
        run("watched");
        let pinned = spawns.pin(&["watched".to_string()]);
        for i in 0..102 {
            run(&format!("other-{i}"));
        }
        assert!(spawns.ended_elsewhere("watched").is_some());
        drop(pinned);
        run("one-more");
        assert!(
            spawns.ended_elsewhere("watched").is_none(),
            "let go, it is the oldest to go"
        );
    }

    #[test]
    fn roster_retains_foreground_and_cancelled_runs_but_scopes_parent() {
        let spawns = service();
        spawns.register(
            "fg",
            "p",
            "p",
            "explore",
            "Explore task",
            false,
            CancellationToken::new(),
            Default::default(),
        );
        spawns.register(
            "bg",
            "p",
            "p",
            "review",
            "Review task",
            true,
            CancellationToken::new(),
            Default::default(),
        );
        spawns.register(
            "other",
            "q",
            "q",
            "review",
            "Review task",
            true,
            CancellationToken::new(),
            Default::default(),
        );
        assert!(spawns.cancel("q", "fg").is_none());
        spawns.finish(
            "fg",
            AgentNoticeStatus::Completed,
            "done".into(),
            None,
            None,
            Default::default(),
        );
        spawns.finish(
            "bg",
            AgentNoticeStatus::Cancelled,
            "stopped".into(),
            None,
            None,
            Default::default(),
        );
        let rows = spawns.roster_of("p");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].status, rb_ipc::AgentRunStatus::Succeeded);
        assert!(!rows[0].background);
        assert_eq!(rows[1].status, rb_ipc::AgentRunStatus::Cancelled);
        assert!(rows[1].background);
        spawns.close_session("p");
        assert!(spawns.roster_of("p").is_empty());
        assert_eq!(spawns.roster_of("q").len(), 1);
    }

    #[test]
    fn default_fanout_does_not_limit_live_children() {
        let spawns = Arc::new(service());
        let limit = rb_schema::config::SpawnOptions::default().max_live;
        let _slots: Vec<_> = (0..32)
            .map(|i| {
                spawns
                    .reserve_live(&format!("child{i}"), "root", limit)
                    .unwrap()
            })
            .collect();
    }

    #[test]
    fn live_children_count_per_root_tree() {
        let spawns = Arc::new(service());
        // Two live runs of root `p`, one of them nested below an ended
        // parent; one live run of another root.
        spawns.register(
            "c1",
            "p",
            "p",
            "explore",
            "Explore task",
            false,
            CancellationToken::new(),
            Default::default(),
        );
        spawns.register(
            "g",
            "c1",
            "p",
            "explore",
            "Nested task",
            true,
            CancellationToken::new(),
            Default::default(),
        );
        spawns.register(
            "other",
            "q",
            "q",
            "explore",
            "Elsewhere",
            true,
            CancellationToken::new(),
            Default::default(),
        );
        // An ended run and a cancelled one free their slots.
        spawns.register(
            "done",
            "p",
            "p",
            "explore",
            "Finished",
            true,
            CancellationToken::new(),
            Default::default(),
        );
        spawns
            .finish(
                "done",
                AgentNoticeStatus::Completed,
                "done".into(),
                None,
                None,
                Default::default(),
            )
            .unwrap();
        let stopped = CancellationToken::new();
        spawns.register(
            "halted",
            "p",
            "p",
            "explore",
            "Halted",
            true,
            stopped.clone(),
            Default::default(),
        );
        stopped.cancel();
        // The ended foreground parent `c1` leaves the table, so only `g`
        // and nothing else answers for `p` beside it.
        spawns
            .finish(
                "c1",
                AgentNoticeStatus::Completed,
                "done".into(),
                None,
                None,
                Default::default(),
            )
            .unwrap();
        for root in ["p", "q"] {
            assert!(spawns.reserve_live("next", root, 1).is_err());
            let preparing = spawns.reserve_live("next", root, 2).unwrap();
            assert!(spawns.reserve_live("sibling", root, 2).is_err());
            assert!(spawns.reserve_live("independent", "nobody", 1).is_ok());
            drop(preparing);
            assert!(spawns.reserve_live("sibling", root, 2).is_ok());
        }
    }

    #[test]
    fn a_foreground_run_leaves_the_table_when_it_ends() {
        let spawns = service();
        spawns.register(
            "c1",
            "p",
            "p",
            "explore",
            "Explore task",
            false,
            CancellationToken::new(),
            Default::default(),
        );
        assert_eq!(spawns.runs_of("p").len(), 1);
        let outcome = spawns
            .finish(
                "c1",
                AgentNoticeStatus::Completed,
                "done".into(),
                None,
                None,
                Default::default(),
            )
            .expect("recorded");
        assert_eq!(outcome.output, "done");
        assert!(spawns.runs_of("p").is_empty());
        assert!(
            spawns
                .finish(
                    "c1",
                    AgentNoticeStatus::Failed,
                    "late".into(),
                    None,
                    None,
                    Default::default(),
                )
                .is_none(),
            "an end is recorded once"
        );
    }

    #[test]
    fn the_end_of_a_background_run_is_reported_once() {
        let spawns = service();
        spawns.register(
            "c1",
            "p",
            "p",
            "explore",
            "Explore task",
            true,
            CancellationToken::new(),
            Default::default(),
        );
        assert!(
            !spawns.claim_report("c1"),
            "nothing to report while it runs"
        );
        assert!(spawns.has_running_background("p"));
        spawns.finish(
            "c1",
            AgentNoticeStatus::Completed,
            "done".into(),
            None,
            None,
            Default::default(),
        );
        assert!(!spawns.has_running_background("p"));
        assert!(spawns.claim_report("c1"));
        assert!(!spawns.claim_report("c1"));
        assert_eq!(
            spawns
                .view("c1")
                .and_then(|view| view.outcome)
                .map(|o| o.status),
            Some(AgentNoticeStatus::Completed)
        );
    }

    #[test]
    fn a_reopened_run_is_a_new_generation_and_reports_only_itself() {
        let spawns = service();
        spawns.register(
            "c1",
            "p",
            "p",
            "explore",
            "Explore task",
            true,
            CancellationToken::new(),
            Default::default(),
        );
        assert_eq!(spawns.generation("c1"), 0, "the first run is generation 0");
        spawns.finish(
            "c1",
            AgentNoticeStatus::Completed,
            "one".into(),
            None,
            None,
            Default::default(),
        );
        assert!(
            spawns.claim_report_of("c1", 0),
            "the note of the first run reports that run"
        );
        // The run is reported now, so a resume may reopen it: a new
        // generation, whose report is not the old note's to claim.
        spawns.reopen(
            "c1",
            "p",
            "p",
            "explore",
            "Explore task",
            "explore-task",
            true,
            CancellationToken::new(),
            Default::default(),
        );
        assert_eq!(spawns.generation("c1"), 1);
        spawns.finish(
            "c1",
            AgentNoticeStatus::Completed,
            "two".into(),
            None,
            None,
            Default::default(),
        );
        assert!(
            !spawns.claim_report_of("c1", 0),
            "the first run's notice cannot claim the second run's report"
        );
        assert!(spawns.claim_report_of("c1", 1));
        assert_eq!(
            spawns
                .view("c1")
                .and_then(|view| view.outcome)
                .map(|o| o.output),
            Some("two".into()),
            "the report was the second run's"
        );
    }

    #[test]
    fn closing_a_session_cancels_its_runs_and_no_others() {
        let spawns = service();
        let mine = CancellationToken::new();
        let theirs = CancellationToken::new();
        spawns.register(
            "c1",
            "p",
            "p",
            "explore",
            "Explore task",
            true,
            mine.clone(),
            Default::default(),
        );
        spawns.register(
            "c2",
            "q",
            "q",
            "explore",
            "Explore task",
            true,
            theirs.clone(),
            Default::default(),
        );
        spawns.close_session("p");
        assert!(mine.is_cancelled());
        assert!(!theirs.is_cancelled());
        assert!(spawns.view("c1").is_none());
        assert!(spawns.view("c2").is_some());
    }

    #[test]
    fn a_session_cancels_only_its_own_runs() {
        let spawns = service();
        let token = CancellationToken::new();
        spawns.register(
            "c1",
            "p",
            "p",
            "explore",
            "Explore task",
            true,
            token.clone(),
            Default::default(),
        );
        assert!(spawns.cancel("q", "c1").is_none());
        assert!(!token.is_cancelled());
        assert!(spawns.cancel("p", "c1").is_some());
        assert!(token.is_cancelled());
    }

    #[tokio::test]
    async fn wait_returns_when_every_run_ended_or_the_time_is_up() {
        let spawns = Arc::new(service());
        spawns.register(
            "c1",
            "p",
            "p",
            "a",
            "Task a",
            true,
            CancellationToken::new(),
            Default::default(),
        );
        spawns.register(
            "c2",
            "p",
            "p",
            "b",
            "Task b",
            true,
            CancellationToken::new(),
            Default::default(),
        );
        let ids = vec!["c1".to_string(), "c2".to_string()];

        let timed_out = spawns
            .wait("p", &ids, Duration::from_millis(50), None)
            .await
            .expect("known ids");
        assert!(timed_out.iter().all(|view| view.outcome.is_none()));

        let waiter = {
            let spawns = spawns.clone();
            let ids = ids.clone();
            tokio::spawn(async move { spawns.wait("p", &ids, Duration::from_secs(30), None).await })
        };
        tokio::time::sleep(Duration::from_millis(20)).await;
        spawns.finish(
            "c1",
            AgentNoticeStatus::Completed,
            "one".into(),
            None,
            None,
            Default::default(),
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!waiter.is_finished(), "c2 still runs");
        spawns.finish(
            "c2",
            AgentNoticeStatus::Failed,
            "two".into(),
            None,
            None,
            Default::default(),
        );
        let views = tokio::time::timeout(Duration::from_secs(5), waiter)
            .await
            .expect("the wait ends")
            .expect("join")
            .expect("known ids");
        assert!(views.iter().all(|view| view.outcome.is_some()));

        let unknown = spawns
            .wait("p", &["nope".to_string()], Duration::from_millis(10), None)
            .await;
        assert_eq!(unknown, Err("unknown spawn_id: nope".to_string()));
    }

    fn reg(spawns: &SpawnService, id: &str, parent: &str, focus: &str) {
        spawns.register(
            id,
            parent,
            parent,
            "explore",
            focus,
            true,
            CancellationToken::new(),
            Default::default(),
        );
    }

    #[test]
    fn aliases_are_slugged_unique_per_parent_and_bounded() {
        let spawns = service();
        reg(&spawns, "a", "p", "Fix the Parser!");
        reg(&spawns, "b", "p", "Fix the parser");
        reg(&spawns, "c", "p", "fix the parser");
        reg(&spawns, "d", "q", "Fix the parser");
        reg(&spawns, "e", "p", "  ");
        reg(&spawns, "f", "p", "ünï");
        reg(
            &spawns,
            "g",
            "p",
            "a very long focus text that goes on and on",
        );
        reg(
            &spawns,
            "h",
            "p",
            "a very long focus text that goes on and on",
        );
        let alias = |run: &str, parent: &str| {
            spawns
                .roster_of(parent)
                .into_iter()
                .find(|row| row.run_id == run)
                .unwrap()
                .alias
        };
        assert_eq!(alias("a", "p"), "fix-the-parser");
        assert_eq!(alias("b", "p"), "fix-the-parser-2");
        assert_eq!(alias("c", "p"), "fix-the-parser-3");
        assert_eq!(alias("d", "q"), "fix-the-parser");
        assert_eq!(alias("e", "p"), "explore");
        assert_eq!(alias("f", "p"), "n");
        assert_eq!(alias("g", "p"), "a-very-long-focus-text-t");
        assert_eq!(alias("h", "p"), "a-very-long-focus-text-2");
        for row in spawns.roster_of("p") {
            assert!(row.alias.len() <= MAX_ALIAS_CHARS, "{}", row.alias);
            assert!(
                row.alias
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
            );
        }
    }

    #[test]
    fn alias_survives_the_run_ending() {
        let spawns = service();
        reg(&spawns, "a", "p", "Task");
        spawns.finish(
            "a",
            AgentNoticeStatus::Completed,
            "done".into(),
            None,
            None,
            Default::default(),
        );
        reg(&spawns, "b", "p", "Task");
        let rows = spawns.roster_of("p");
        assert_eq!(rows[0].alias, "task");
        assert_eq!(rows[1].alias, "task-2");
    }

    fn tool_events(spawns: &SpawnService, id: &str, name: &str, json: &str) -> Vec<bool> {
        let call = "t1".to_string();
        let mut changed = vec![spawns.observe(
            id,
            &ServerEvent::AssistantToolUseStart {
                id: call.clone(),
                name: name.into(),
            },
        )];
        for chunk in json.as_bytes().chunks(5) {
            changed.push(spawns.observe(
                id,
                &ServerEvent::AssistantToolUseDelta {
                    id: call.clone(),
                    partial_json: String::from_utf8_lossy(chunk).into_owned(),
                },
            ));
        }
        changed.push(spawns.observe(id, &ServerEvent::AssistantToolUseStop { id: call }));
        changed
    }

    #[test]
    fn last_action_follows_tool_calls_and_survives_their_end() {
        let spawns = service();
        reg(&spawns, "c", "p", "work");
        spawns.set_model(
            "c",
            "anthropic/claude-sonnet-5-5",
            Some(rb_schema::model::ReasoningEffort::High),
            Some(200_000),
        );
        let row = spawns.roster_of("p").remove(0);
        assert_eq!(row.model.as_deref(), Some("anthropic/claude-sonnet-5-5"));
        assert_eq!(row.context_window, Some(200_000));
        assert_eq!(
            row.reasoning_effort,
            Some(rb_schema::model::ReasoningEffort::High)
        );
        assert_eq!(row.last_action, None);

        spawns.observe(
            "c",
            &ServerEvent::AssistantToolUseStart {
                id: "t0".into(),
                name: "read_file".into(),
            },
        );
        assert_eq!(
            spawns.roster_of("p")[0].last_action,
            None,
            "not before the arguments"
        );
        let changed = tool_events(&spawns, "c", "read_file", r#"{"path":"src/a/engine.rs"}"#);
        assert!(*changed.last().unwrap(), "the finished arguments set it");
        assert_eq!(
            spawns.roster_of("p")[0].last_action.as_deref(),
            Some("Read engine.rs")
        );

        // The end of the call keeps the text.
        spawns.observe(
            "c",
            &ServerEvent::ToolExecuted {
                tool: "read_file".into(),
                args: serde_json::json!({}),
                result: String::new(),
            },
        );
        assert_eq!(
            spawns.roster_of("p")[0].last_action.as_deref(),
            Some("Read engine.rs")
        );

        tool_events(
            &spawns,
            "c",
            "shell",
            r#"{"command":"cargo test\n  -p rb-tui"}"#,
        );
        assert_eq!(
            spawns.roster_of("p")[0].last_action.as_deref(),
            Some("Running cargo tests")
        );
        tool_events(&spawns, "c", "edit_file", r#"{"path":"src/foo.rs"}"#);
        assert_eq!(
            spawns.roster_of("p")[0].last_action.as_deref(),
            Some("Edit src/foo.rs")
        );
        // Repeating the same call changes nothing the parent must hear.
        let again = tool_events(&spawns, "c", "edit_file", r#"{"path":"src/foo.rs"}"#);
        assert!(again.iter().all(|c| !c));
    }

    #[test]
    fn the_display_summary_never_replaces_the_status_for_the_parent_model() {
        let spawns = service();
        reg(&spawns, "c", "p", "work");
        spawns.observe(
            "c",
            &ServerEvent::AssistantThinkingDelta {
                text: "Checking".into(),
            },
        );
        spawns.observe(
            "c",
            &ServerEvent::AssistantThinkingSummary {
                text: "Reviewing parser changes.".into(),
            },
        );
        assert_eq!(
            spawns.last_action("c").as_deref(),
            Some("Reviewing parser changes.")
        );
        assert_eq!(
            spawns.view("c").unwrap().activity.as_deref(),
            Some("thinking")
        );
    }

    #[test]
    fn last_action_is_one_clean_clipped_line() {
        let long = format!("{{\"path\":\"a\\u001b[31m/{}\"}}", "x".repeat(300));
        let spawns = service();
        reg(&spawns, "c", "p", "work");
        tool_events(&spawns, "c", "edit_file", &long);
        let text = spawns.roster_of("p")[0].last_action.clone().unwrap();
        assert!(text.chars().count() <= MAX_ACTION_CHARS);
        assert!(text.ends_with('…'));
        assert!(!text.chars().any(char::is_control));
        // Unparseable arguments fall back to the tool's name.
        tool_events(&spawns, "c", "grep", "{not json");
        assert_eq!(
            spawns.roster_of("p")[0].last_action.as_deref(),
            Some("Search")
        );
    }

    #[test]
    fn last_action_leaves_secrets_and_patterns_out() {
        let say = |name: &str, json: &str| {
            let spawns = service();
            reg(&spawns, "c", "p", "work");
            tool_events(&spawns, "c", name, json);
            spawns.roster_of("p")[0].last_action.clone().unwrap()
        };
        let shell = |command: &str| {
            say(
                "shell",
                &serde_json::json!({ "command": command }).to_string(),
            )
        };
        assert_eq!(shell("cargo test -p rb-tui"), "Running cargo tests");
        assert_eq!(shell("git status --short"), "Checking working tree status");
        assert_eq!(
            shell("curl -H 'Authorization: Bearer ghp_x' https://a.b"),
            "Fetching a URL"
        );
        assert_eq!(shell("curl https://a.b/?token=1"), "Fetching a URL");
        assert_eq!(shell("TOKEN=abc ./run.sh"), "Running a shell command");
        assert_eq!(shell("/usr/bin/env FOO"), "Running env");
        assert_eq!(shell("ls"), "Listing directory contents");
        assert_eq!(
            shell("cd work && ls; cargo test -p parser"),
            "Running cargo tests"
        );
        assert_eq!(shell("cd src && rg -n SECRET"), "Searching file contents");
        assert_eq!(shell("git -C . diff"), "Reviewing changes");
        assert_eq!(shell("echo secret"), "Running echo");
        assert_eq!(shell("ls 'x && git status'"), "Listing directory contents");
        assert_eq!(
            say(
                "web_fetch",
                r#"{"url":"https://user:pw@docs.rs:443/x?key=secret#f"}"#
            ),
            "Fetch docs.rs"
        );
        assert_eq!(say("web_fetch", r#"{"url":"file:///etc/passwd"}"#), "Fetch");
        assert_eq!(
            say("grep", r#"{"pattern":"AKIA[0-9A-Z]+","path":"src"}"#),
            "Search src"
        );
        assert_eq!(say("glob", r#"{"pattern":"**/*.pem"}"#), "Search");
    }

    #[test]
    fn a_large_write_keeps_its_path() {
        let big = format!(
            r#"{{"path":"src/big.rs","content":"{}"}}"#,
            "x".repeat(40_000)
        );
        let spawns = service();
        reg(&spawns, "c", "p", "work");
        tool_events(&spawns, "c", "write_file", &big);
        assert_eq!(
            spawns.roster_of("p")[0].last_action.as_deref(),
            Some("Write src/big.rs")
        );
        assert_eq!(
            lenient_path(r#"{"content":"a","file_path":"a\"b.rs","#),
            Some(serde_json::json!({ "path": "a\"b.rs" }))
        );
    }

    /// A resume reopens the run table entry: same id and alias, a fresh
    /// token, no outcome, unreported, and the roster row running again.
    #[test]
    fn a_reopened_run_keeps_its_id_and_alias_with_a_fresh_state() {
        let spawns = service();
        spawns.register(
            "c",
            "p",
            "p",
            "scout",
            "Map parser",
            false,
            CancellationToken::new(),
            Default::default(),
        );
        let alias = spawns.view("c").unwrap().alias;
        assert_eq!(alias, "map-parser");
        spawns.finish(
            "c",
            AgentNoticeStatus::Completed,
            "done".into(),
            None,
            None,
            Default::default(),
        );
        // A foreground run left the table; the roster row stays, finished.
        assert!(spawns.view("c").is_none());
        assert_eq!(
            spawns.roster_of("p").remove(0).status,
            rb_ipc::AgentRunStatus::Succeeded
        );
        let token = CancellationToken::new();
        let kept = spawns.reopen(
            "c",
            "p",
            "p",
            "scout",
            "Map parser",
            &alias,
            false,
            token.clone(),
            Default::default(),
        );
        assert_eq!(kept, alias, "the reopened run keeps its alias");
        let view = spawns.view("c").expect("the run is back in the table");
        assert_eq!(view.id, "c");
        assert!(view.outcome.is_none(), "the reopened run has no outcome");
        assert!(!view.reported, "the reopened run is unreported");
        assert_eq!(
            spawns.roster_of("p").remove(0).status,
            rb_ipc::AgentRunStatus::Running
        );
        // The reopened run is addressable again: spawn_cancel reaches it.
        let stopped = spawns
            .cancel("p", "c")
            .expect("the reopened run can be stopped");
        assert!(stopped.outcome.is_none());
        assert!(token.is_cancelled());
    }

    /// A resume after the roster forgot the child, when another run has
    /// since taken its alias: the reopened run yields the name.
    #[test]
    fn a_reopened_run_yields_an_alias_another_run_took() {
        let spawns = service();
        spawns.register(
            "c",
            "p",
            "p",
            "scout",
            "Map parser",
            true,
            CancellationToken::new(),
            Default::default(),
        );
        let alias = spawns.view("c").unwrap().alias;
        spawns.finish(
            "c",
            AgentNoticeStatus::Completed,
            "done".into(),
            None,
            None,
            Default::default(),
        );
        // The parent closed, so the roster forgot both rows; a new run of
        // the same focus took the alias the first run had.
        spawns.close_session("p");
        assert!(spawns.roster_of("p").is_empty());
        spawns.register(
            "other",
            "p",
            "p",
            "scout",
            "Map parser",
            true,
            CancellationToken::new(),
            Default::default(),
        );
        assert_eq!(spawns.view("other").unwrap().alias, "map-parser");
        let yielded = spawns.reopen(
            "c",
            "p",
            "p",
            "scout",
            "Map parser",
            &alias,
            true,
            CancellationToken::new(),
            Default::default(),
        );
        assert_eq!(yielded, "map-parser-2");
        let rows = spawns.roster_of("p");
        assert_eq!(rows.len(), 2);
        assert!(
            rows.iter()
                .any(|row| row.run_id == "c" && row.alias == "map-parser-2")
        );
        assert!(
            rows.iter()
                .any(|row| row.run_id == "other" && row.alias == "map-parser")
        );
    }

    /// The action id of an owner resume: the first claim remembers the child,
    /// a retry of it reports that run, and a refusal gives the id back.
    #[test]
    fn resume_action_claims_are_remembered_and_given_back() {
        let spawns = service();
        let (remembered, first) = spawns.claim_resume_action("p", "act-1", "c1");
        assert_eq!((remembered.as_str(), first), ("c1", true));
        // A retry of the same action is not a new resume, whatever child it
        // names now — the child it resumed included.
        let (remembered, first) = spawns.claim_resume_action("p", "act-1", "c1");
        assert_eq!((remembered.as_str(), first), ("c1", false));
        let (remembered, first) = spawns.claim_resume_action("p", "act-1", "c2");
        assert_eq!((remembered.as_str(), first), ("c1", false));
        // Another parent's action of the same id is its own.
        let (remembered, first) = spawns.claim_resume_action("q", "act-1", "c2");
        assert_eq!((remembered.as_str(), first), ("c2", true));
        // A refusal frees the id only for the child it stood for.
        spawns.forget_resume_action("p", "act-1", "c2");
        let (remembered, first) = spawns.claim_resume_action("p", "act-1", "c9");
        assert_eq!((remembered.as_str(), first), ("c1", false));
        spawns.forget_resume_action("p", "act-1", "c1");
        let (remembered, first) = spawns.claim_resume_action("p", "act-1", "c9");
        assert_eq!((remembered.as_str(), first), ("c9", true));
        // Closing the parent forgets its claims.
        spawns.close_session("p");
        let (_, first) = spawns.claim_resume_action("p", "act-2", "c1");
        assert!(first);
    }
}
