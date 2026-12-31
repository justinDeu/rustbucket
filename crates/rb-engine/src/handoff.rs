//! The engine's side of a daemon swap, over its admission fence
//! (`rb_script::admission`): begin a drain, report what it waits for, close
//! admission once nothing runs, checkpoint, reopen.
//!
//! A drain has no timeout. It waits for running turns, the turns that wait
//! for an approval's answer, the child agents and teams they started, armed
//! monitors and background jobs, and says what it waits for on every change
//! and every tick. Nothing new starts meanwhile: input is queued, wakes and
//! commands wait. Dropping the drain reopens the same engine.
use crate::Engine;
use anyhow::Result;
use anyhow::anyhow;
use rb_ipc::ServerEvent;
use rb_ipc::swap::{SwapEvent, WaitItem, WaitKind};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::time::{Duration, Instant};

pub use rb_script::admission::{AdmissionError, Lifecycle, Operation};

/// What keeps a swap from going ahead. A supervisor or a client acts on the
/// kind; the message says where and what to do.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HandoffBlocker {
    /// The daemon's Lua VM cannot be created, so neither the candidate nor
    /// a rollback could come up. An error in a config file is not this.
    Config,
    /// Another supervisor holds the handoff, or another swap runs.
    HandoffBusy,
    /// A journal past the old daemon's exit needs `rustbucket server handoff recover`.
    InterruptedActivation,
    /// The supervisor that drove the swap exited before finishing.
    SupervisorGone,
    /// The owner stopped waiting (Ctrl-C in `rustbucket update`).
    Cancelled,
    /// The request was refused before anything was fenced: a bad candidate,
    /// a session without self-dev rights.
    Refused,
    /// A kind from a newer daemon.
    #[serde(other)]
    Other,
}

/// A swap refused for a reason that a retry alone does not clear.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct HandoffRefusal {
    pub blocker: HandoffBlocker,
    pub message: String,
}

impl HandoffRefusal {
    pub fn new(blocker: HandoffBlocker, message: impl Into<String>) -> Self {
        Self {
            blocker,
            message: message.into(),
        }
    }

    /// The first refusal in `error`'s chain.
    pub fn of(error: &anyhow::Error) -> Option<&Self> {
        error.chain().find_map(|cause| cause.downcast_ref::<Self>())
    }
}

impl std::fmt::Display for HandoffRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for HandoffRefusal {}

/// What a `selfdev_reload` call asks of the host that runs swaps.
#[derive(Clone, Debug)]
pub struct SelfdevRequest {
    pub session_id: String,
    pub call_id: String,
    /// The candidate binary, canonical, under the session's workspace build
    /// output.
    pub binary: std::path::PathBuf,
    pub sha256: String,
    /// `selfdev:<workspace>@<commit>`.
    pub provenance: String,
}

/// The host that runs swaps: the daemon's control server. The engine asks it
/// for a swap on behalf of a parked `selfdev_reload` call.
#[async_trait::async_trait]
pub trait SwapHost: Send + Sync {
    /// Ask for a swap onto `request.binary`. A swap that is already pending
    /// takes the request on: one swap serves every requester, with the
    /// newest candidate. Returns the swap's generation.
    async fn request_selfdev(&self, request: SelfdevRequest) -> Result<u64>;
    /// Stop waiting for the swap that drains now (the owner's `/swap
    /// cancel`). `generation` names it when the client knows it.
    fn cancel_swap(&self, generation: Option<u64>) -> Result<()>;
}

/// The engine's record of swaps: the host that runs them, and the latest
/// outcome each session saw, sent again when a client attaches.
pub(crate) struct Swaps {
    host: StdMutex<Option<Arc<dyn SwapHost>>>,
    /// Paused background child session -> (swap generation, parent session).
    pub(crate) paused_children: StdMutex<HashMap<String, (u64, String)>>,
    outcomes: StdMutex<HashMap<String, SwapEvent>>,
    /// What the update check found last, for a client that attaches later.
    update: StdMutex<Option<rb_ipc::swap::UpdateEvent>>,
    /// Unix seconds of the last turn start or message.
    activity: std::sync::atomic::AtomicU64,
    /// A swap is in flight that will answer the parked `selfdev_reload`
    /// calls: this daemon drains for one, or starts dormant after one. A
    /// parked call with none in flight is stale and is answered at once.
    /// The generation of that swap.
    pub(crate) answers_parked: StdMutex<Option<u64>>,
    /// How each swap of this daemon's life answered its parked calls, for a
    /// call that parks only after that (its turn was still finishing the
    /// batch), by generation.
    pub(crate) parked_outcomes: StdMutex<HashMap<u64, crate::ParkedOutcome>>,
}

impl Default for Swaps {
    fn default() -> Self {
        Self {
            host: StdMutex::default(),
            paused_children: StdMutex::default(),
            outcomes: StdMutex::default(),
            update: StdMutex::default(),
            activity: std::sync::atomic::AtomicU64::new(rb_schema::transcript::now_unix()),
            answers_parked: StdMutex::default(),
            parked_outcomes: StdMutex::default(),
        }
    }
}

impl Engine {
    /// Admission for work that goes on while a swap drains: the scripts and
    /// tools of running turns, approval answers, reads.
    pub(crate) fn admit_operation(&self) -> Result<Operation, AdmissionError> {
        self.lifecycle.admit()
    }

    /// Admission for work that starts something new: refused from the
    /// moment a swap begins to drain.
    pub(crate) fn admit_start(&self) -> Result<Operation, AdmissionError> {
        self.lifecycle.admit_start()
    }

    /// Admission for a request that finishes running work (an approval's
    /// answer) or only queues (input): it goes on while a swap drains, until
    /// the drain closes admission.
    pub fn admit_running(&self) -> Result<Operation, AdmissionError> {
        self.admit_operation()
    }

    /// Public admission for protocol-level behavioral mutations: refused
    /// while a swap drains.
    pub fn admit_mutation(&self) -> Result<Operation, AdmissionError> {
        self.admit_start()
    }

    /// Whether a swap drains or is past its drain.
    pub fn swap_draining(&self) -> bool {
        self.lifecycle.is_draining()
    }

    /// Begin a swap's drain: nothing new starts, running work goes on.
    pub fn begin_swap(&self) -> Result<u64, AdmissionError> {
        let epoch = self.lifecycle.begin()?;
        // A failure is this swap's to report, not an earlier one's.
        *self.lifecycle.failure() = None;
        Ok(epoch)
    }

    /// Close admission at once, for a dormant start and for tests: a drain
    /// that finds nothing running and admission already closed.
    pub fn begin_handoff(&self) -> Result<u64, AdmissionError> {
        let epoch = self.lifecycle.begin()?;
        self.lifecycle.close(epoch)?;
        Ok(epoch)
    }

    /// Reopen the same engine. Queued work remains in place; its next explicit
    /// drain can resume it. Running operations are never cancelled.
    pub fn abort_handoff(&self) {
        let generation = self.lifecycle.epoch();
        let _ = self.reopen_handoff(generation);
    }

    pub fn reopen_handoff(&self, generation: u64) -> Result<(), AdmissionError> {
        let _drain = self.lifecycle.try_drain()?;
        self.lifecycle.reopen(generation)
    }

    /// Wait until nothing runs, close admission, wait for the last admitted
    /// work, and checkpoint. No timeout: `progress` hears the wait set when
    /// it changes and every `tick`, with the time spent so far. Dropping the
    /// future, or an error, reopens the engine.
    pub async fn drain_swap(
        &self,
        epoch: u64,
        tick: Duration,
        mut progress: impl FnMut(Vec<WaitItem>, Duration) + Send,
    ) -> Result<()> {
        let _drain = self.lifecycle.try_drain()?;
        self.lifecycle.check(epoch)?;
        let mut rollback = DrainRollback {
            engine: self,
            epoch,
            armed: true,
        };
        let result = async {
            let started = Instant::now();
            let mut seen: HashMap<String, u64> = HashMap::new();
            let mut titles = Titles::default();
            let mut reported: Option<(Vec<WaitItem>, Instant)> = None;
            let mut closed = self.lifecycle.is_fenced();
            loop {
                let mut wait = self.wait_set(&mut seen, &mut titles).await;
                if wait.is_empty() {
                    if !closed {
                        // Nothing runs: close admission and look again, so
                        // work admitted in between is not missed.
                        self.lifecycle.close(epoch)?;
                        closed = true;
                        continue;
                    }
                    if self.lifecycle.try_quiesce(epoch)? {
                        break;
                    }
                    wait.push(WaitItem {
                        kind: WaitKind::Work,
                        session: String::new(),
                        title: format!(
                            "{} admitted operation(s): hooks, served calls or deliveries",
                            self.lifecycle.operations()
                        ),
                        since: first_seen(&mut seen, "work"),
                        pid: None,
                        id: None,
                    });
                }
                let due = match &reported {
                    Some((last, at)) => *last != wait || at.elapsed() >= tick,
                    None => true,
                };
                if due {
                    progress(wait.clone(), started.elapsed());
                    reported = Some((wait, Instant::now()));
                }
                tokio::select! {
                    () = self.lifecycle.changed() => {}
                    () = tokio::time::sleep(Duration::from_millis(250)) => {}
                }
            }
            self.development.drain_handoff().await?;
            // A job that ended during the drain left its notice claimed,
            // waiting for a turn that cannot start now: decide it.
            self.injects.settle_claims();
            self.checkpoint_handoff(epoch).await?;
            self.lifecycle.check(epoch)?;
            Ok::<(), anyhow::Error>(())
        }
        .await;
        match result {
            Ok(()) => {
                rollback.armed = false;
                Ok(())
            }
            Err(error) => {
                self.set_handoff_failure(format!("{error:#}"));
                Err(error)
            }
        }
    }

    /// [`Engine::drain_swap`] bounded by `within`: past it the drain reopens
    /// and fails, naming what it still waited for.
    pub async fn drain_handoff(&self, generation: u64, within: Duration) -> Result<()> {
        let last = StdMutex::new(Vec::new());
        let drained = tokio::time::timeout(
            within,
            self.drain_swap(generation, within, |wait, _| {
                *last.lock().unwrap_or_else(|e| e.into_inner()) = wait;
            }),
        )
        .await;
        match drained {
            Ok(result) => result,
            Err(_) => {
                let waiting = last
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .iter()
                    .map(|item| {
                        let mut label = format!("{:?} {}", item.kind, item.title);
                        if !item.session.is_empty() {
                            label.push_str(&format!(" (session {})", item.session));
                        }
                        if let Some(id) = &item.id {
                            label.push_str(&format!(" [{id}]"));
                        }
                        label
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                let reason = format!(
                    "handoff drain timed out after {}s waiting for {waiting}; admission reopened",
                    within.as_secs()
                );
                self.set_handoff_failure(reason.clone());
                Err(anyhow!(reason))
            }
        }
    }

    /// Fallible checkpoint, with no shutdown hooks or process cancellation.
    pub async fn flush_handoff(&self, generation: u64) -> Result<()> {
        let _drain = self.lifecycle.try_drain()?;
        self.checkpoint_handoff(generation).await
    }

    async fn checkpoint_handoff(&self, generation: u64) -> Result<()> {
        self.lifecycle.check(generation)?;
        if !self.lifecycle.is_quiesced() {
            return Err(anyhow!("handoff has not drained"));
        }
        self.lifecycle.quiet(generation).await?;
        self.lifecycle.quiet_children(generation).await?;
        self.write_handoff_owners().await?;
        self.write_handoff_live_sessions().await?;
        let handles: Vec<_> = self.sessions.records().await.values().cloned().collect();
        for handle in handles {
            self.log.save(&*handle.lock().await).await?;
        }
        self.inputs.flush_durable()?;
        self.injects.flush_durable()?;
        self.store.flush_durable().await?;
        self.lifecycle.check(generation)?;
        Ok(())
    }

    /// What a drain waits for, now. `seen` keeps when each piece was first
    /// seen, for the work whose start the engine does not keep; `titles`
    /// caches session titles across the drain's passes.
    async fn wait_set(
        &self,
        seen: &mut HashMap<String, u64>,
        titles: &mut Titles,
    ) -> Vec<WaitItem> {
        let mut wait = Vec::new();
        let mut turns: Vec<String> = self.turn_slots.ids();
        turns.sort();
        for id in turns {
            let parent = self.child_parent(&id).await;
            let since = first_seen(seen, &format!("turn:{id}"));
            let (kind, session) = match parent {
                Some(parent) => (WaitKind::Child, parent),
                None => (WaitKind::Turn, id.clone()),
            };
            let mut title = titles.of(self, &id).await;
            if kind == WaitKind::Child && title != id {
                title.push_str(&format!(" [{id}]"));
            }
            wait.push(WaitItem {
                kind,
                session,
                title,
                since,
                pid: None,
                id: None,
            });
        }
        let mut asking: Vec<(String, String)> = self
            .pending_approvals
            .lock()
            .await
            .values()
            .map(|pending| (pending.session_id.clone(), pending.tool_name.clone()))
            .collect();
        asking.sort();
        asking.dedup_by(|a, b| a.0 == b.0);
        for (id, tool) in asking {
            let title = format!(
                "{} (waits for approval of {tool})",
                titles.of(self, &id).await
            );
            wait.push(WaitItem {
                kind: WaitKind::Turn,
                since: first_seen(seen, &format!("approval:{id}")),
                session: id,
                title,
                pid: None,
                id: None,
            });
        }
        let mut ids: Vec<String> = self.sessions.records().await.keys().cloned().collect();
        ids.sort();
        for id in &ids {
            for run in self
                .spawns
                .runs_of(id)
                .into_iter()
                .filter(|run| run.background && run.outcome.is_none())
            {
                let session = titles.of(self, id).await;
                wait.push(WaitItem {
                    kind: WaitKind::Child,
                    session: id.clone(),
                    title: format!("background agent {} ({}) · {session}", run.alias, run.agent),
                    since: first_seen(seen, &format!("run:{}", run.id)),
                    pid: None,
                    id: Some(run.id),
                });
            }
            let running = self.team_runtime.teams.read().await.running_members(id);
            for (team, member, child) in running {
                wait.push(WaitItem {
                    kind: WaitKind::Child,
                    session: id.clone(),
                    title: format!("team {team}: {member} [{child}]"),
                    since: first_seen(seen, &format!("team:{child}")),
                    pid: None,
                    id: None,
                });
            }
        }
        for (monitor, session, command) in self.monitors.armed().await {
            wait.push(WaitItem {
                kind: WaitKind::Monitor,
                session,
                title: command,
                since: first_seen(seen, &format!("monitor:{monitor}")),
                pid: None,
                id: Some(monitor.clone()),
            });
        }
        for (session, job) in self.jobs.running() {
            wait.push(WaitItem {
                kind: WaitKind::Job,
                session,
                title: job.command.clone(),
                since: job.started_at,
                pid: None,
                id: Some(job.id.clone()),
            });
        }
        if self.jobs.has_unsettled_work() && !self.jobs.any_running() {
            wait.push(WaitItem {
                kind: WaitKind::Work,
                session: String::new(),
                title: "a finished job's notice is being delivered".into(),
                since: first_seen(seen, "job-delivery"),
                pid: None,
                id: None,
            });
        }
        if self.development.has_unsettled_work().await {
            wait.push(WaitItem {
                kind: WaitKind::Job,
                session: String::new(),
                title: "a durable development operation".into(),
                since: first_seen(seen, "development"),
                pid: None,
                id: None,
            });
        }
        if self.lifecycle.has_stuck_actor() {
            wait.push(WaitItem {
                kind: WaitKind::Work,
                session: String::new(),
                title: "a Lua callback past its budget".into(),
                since: first_seen(seen, "stuck"),
                pid: None,
                id: None,
            });
        }
        wait
    }

    /// The parent of a live child session, `None` for a top-level one.
    async fn child_parent(&self, id: &str) -> Option<String> {
        let handle = self.get_session(id).await?;
        // A running turn holds its record; the parent is fixed at spawn and
        // the store's index has it.
        if let Ok(record) = handle.try_lock() {
            return record.parent_id.clone();
        }
        self.store
            .list()
            .await
            .ok()?
            .into_iter()
            .find(|entry| entry.id == id)
            .and_then(|entry| entry.parent_id)
    }

    pub(crate) fn handoff_failure_slot(&self) -> std::sync::MutexGuard<'_, Option<String>> {
        self.lifecycle.failure()
    }

    /// Why the current swap did not complete. Parked calls are answered
    /// with it.
    pub fn set_handoff_failure(&self, reason: impl Into<String>) {
        *self.handoff_failure_slot() = Some(reason.into());
    }

    pub fn handoff_failure(&self) -> Option<String> {
        self.handoff_failure_slot().clone()
    }

    /// The check a host runs before the old daemon may exit: a Lua VM that
    /// cannot be created refuses the swap while the old daemon still serves.
    pub async fn handoff_preflight(&self) -> Option<HandoffRefusal> {
        self.config_start_error().await.map(|error| {
            HandoffRefusal::new(
                HandoffBlocker::Config,
                format!(
                    "swap refused: the daemon's Lua VM cannot be created ({error}); fix it, then retry. The running daemon is unaffected"
                ),
            )
        })
    }

    /// The daemon's data directory.
    pub fn data_dir(&self) -> &std::path::Path {
        &self.paths.data_dir
    }

    /// `rb.opt.update`, from the daemon VM: the user's `init.lua` only.
    pub fn update_options(&self) -> rb_schema::config::UpdateOptions {
        self.daemon_vm().host().configured_update()
    }

    /// `rb.opt.swap`, from the daemon VM.
    pub fn swap_options(&self) -> rb_schema::config::SwapOptions {
        self.daemon_vm().host().configured_swap()
    }

    /// Tell every attached client the daemon exits for a successor that runs
    /// `to_build`.
    pub async fn announce_restart(&self, to_build: Option<String>) {
        let buses: Vec<Arc<crate::bus::SessionBus>> =
            self.sessions.buses().await.values().cloned().collect();
        for bus in buses {
            bus.send(ServerEvent::Restarting {
                to_build: to_build.clone(),
            });
        }
    }

    /// Note activity: a turn or a message starts. The idle window of a
    /// pending swap counts from the last.
    pub(crate) fn note_activity(&self) {
        self.swaps.activity.store(
            rb_schema::transcript::now_unix(),
            std::sync::atomic::Ordering::Relaxed,
        );
    }

    /// How long the daemon has been idle: nothing a swap's drain would wait
    /// for (no turn, approval, child, team, monitor or job), and nothing
    /// started or was typed. `None` while not idle. An idle-window swap
    /// starts only then, so its drain never holds new work back for long.
    pub async fn idle_for(&self) -> Option<Duration> {
        let mut seen = HashMap::new();
        let mut titles = Titles::default();
        if !self.wait_set(&mut seen, &mut titles).await.is_empty() {
            return None;
        }
        let last = self
            .swaps
            .activity
            .load(std::sync::atomic::Ordering::Relaxed);
        Some(Duration::from_secs(
            rb_schema::transcript::now_unix().saturating_sub(last),
        ))
    }

    /// How many interactive clients are attached to any session.
    pub async fn interactive_clients(&self) -> u32 {
        let buses: Vec<Arc<crate::bus::SessionBus>> =
            self.sessions.buses().await.values().cloned().collect();
        buses.iter().map(|bus| bus.interactive_clients()).sum()
    }

    /// Give the engine the host that runs swaps. The daemon's control server
    /// calls it once it is up.
    pub fn set_swap_host(&self, host: Arc<dyn SwapHost>) {
        *self.swaps.host.lock().unwrap_or_else(|e| e.into_inner()) = Some(host);
    }

    /// Swap `generation` will answer the calls parked on it
    /// (`finish_parked`): the swap's daemon says so when it begins it, and a
    /// dormant start before it serves.
    pub fn expect_parked_outcome(&self, generation: u64) {
        *self
            .swaps
            .answers_parked
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(generation);
    }

    /// The owner's `/swap cancel`: stop waiting for the swap that drains.
    pub fn cancel_swap(&self, generation: Option<u64>) -> Result<()> {
        self.swap_host()
            .ok_or_else(|| anyhow!("this daemon runs no swaps"))?
            .cancel_swap(generation)
    }

    pub(crate) fn swap_host(&self) -> Option<Arc<dyn SwapHost>> {
        self.swaps
            .host
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Tell every attached client how a swap goes. An outcome is kept for
    /// each session it reached, and an attach later hears it again.
    pub async fn broadcast_swap(&self, event: SwapEvent) {
        let buses: Vec<(String, Arc<crate::bus::SessionBus>)> = self
            .sessions
            .buses()
            .await
            .iter()
            .map(|(id, bus)| (id.clone(), bus.clone()))
            .collect();
        if event.is_outcome() {
            let mut outcomes = self
                .swaps
                .outcomes
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            for (id, _) in &buses {
                outcomes.insert(id.clone(), event.clone());
            }
        }
        for (_, bus) in buses {
            bus.send(ServerEvent::DaemonSwap {
                event: event.clone(),
            });
        }
    }

    /// Tell every attached client what the update check found, and keep it
    /// for the clients that attach later.
    pub async fn announce_update(&self, event: rb_ipc::swap::UpdateEvent) {
        *self.swaps.update.lock().unwrap_or_else(|e| e.into_inner()) = Some(event.clone());
        let buses: Vec<Arc<crate::bus::SessionBus>> =
            self.sessions.buses().await.values().cloned().collect();
        for bus in buses {
            bus.send(ServerEvent::Update {
                event: event.clone(),
            });
        }
    }

    /// What the update check found last.
    pub fn update_notice(&self) -> Option<rb_ipc::swap::UpdateEvent> {
        self.swaps
            .update
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Keep `event` as the latest swap outcome of `session_id`, which was
    /// not open when it happened.
    pub fn remember_swap_outcome(&self, session_id: &str, event: SwapEvent) {
        self.swaps
            .outcomes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(session_id.to_string(), event);
    }

    /// The latest swap outcome of `session_id`, for an attach.
    pub fn swap_outcome(&self, session_id: &str) -> Option<SwapEvent> {
        self.swaps
            .outcomes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(session_id)
            .cloned()
    }

    /// Stop running turns at their next safe boundary before a shutdown
    /// saves, so the turn ends between tools rather than killed in one.
    /// Admission stays open so shutdown hooks still run. A turn still
    /// running after `grace` is cancelled, and given `settle` to record that.
    pub async fn stop_turns_for_shutdown(&self, grace: Duration, settle: Duration) {
        self.lifecycle
            .boundary_stop
            .store(true, std::sync::atomic::Ordering::Release);
        let roots: Vec<_> = self
            .sessions
            .buses()
            .await
            .iter()
            .filter(|(_, bus)| !bus.is_child())
            .map(|(id, _)| id.clone())
            .collect();
        let mut work = Vec::new();
        for id in roots {
            if let Some(note) = self.exit_work(&id).await {
                work.push((id, note));
            }
        }
        if !self.wait_turns_ended(grace).await {
            let tokens = self.turn_slots.tokens();
            tracing::warn!(
                turns = tokens.len(),
                "turns did not reach a safe boundary before shutdown; cancelling them"
            );
            for token in tokens {
                token.cancel();
            }
            self.wait_turns_ended(settle).await;
        }
        // save_all_sessions persists these with the final tool results.
        for (id, note) in work {
            if let Some(handle) = self.get_session(&id).await {
                handle.lock().await.messages.push(note);
            }
        }
    }

    async fn wait_turns_ended(&self, within: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + within;
        loop {
            if self.turn_slots.is_empty() {
                return true;
            }
            if tokio::time::Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

/// Session titles, read from the store's index once per drain.
#[derive(Default)]
struct Titles(Option<HashMap<String, String>>);

impl Titles {
    async fn of(&mut self, engine: &Engine, id: &str) -> String {
        if self.0.is_none() {
            let titles = engine
                .store
                .list()
                .await
                .map(|entries| {
                    entries
                        .into_iter()
                        .map(|entry| {
                            let title = entry.display_title();
                            (entry.id, title)
                        })
                        .collect()
                })
                .unwrap_or_default();
            self.0 = Some(titles);
        }
        self.0
            .as_ref()
            .and_then(|titles| titles.get(id).cloned())
            .unwrap_or_else(|| id.to_string())
    }
}

/// When the drain first saw `key`, in Unix seconds.
fn first_seen(seen: &mut HashMap<String, u64>, key: &str) -> u64 {
    *seen
        .entry(key.to_string())
        .or_insert_with(rb_schema::transcript::now_unix)
}

struct DrainRollback<'a> {
    engine: &'a Engine,
    epoch: u64,
    armed: bool,
}
impl Drop for DrainRollback<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.engine.lifecycle.reopen_if_epoch(self.epoch);
        }
    }
}

#[cfg(test)]
mod tests;
