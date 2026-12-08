//! The engine's session operations: open, attach, close and the user's
//! turns. What is live is the [`crate::sessions::Sessions`] subsystem; these
//! `impl Engine` blocks need the store, providers, hooks and buses around it.

use crate::bus::SessionBus;
use crate::{Engine, SessionActivity, SessionRuntime};
use rb_agent::host::SessionHandle;
use rb_agent::session::SessionRecord;
use rb_providers::Provider;
use std::sync::Arc;
use tokio::sync::Mutex;

mod attach;
mod close;
mod open;
pub mod transcript;
mod turn;

pub use attach::Release;
pub use open::OpenOptions;
pub(crate) use open::{format_config_errors, format_plugin_errors};

impl Engine {
    /// Get the per-session permission runtime, if it exists. Returns
    /// `None` for unknown sessions; callers (the agent loop, IPC
    /// handlers) error with `unknown session` when this is None.
    pub async fn get_runtime(&self, session_id: &str) -> Option<Arc<SessionRuntime>> {
        self.sessions.runtime(session_id).await
    }

    pub async fn get_session(&self, id: &str) -> Option<SessionHandle> {
        self.sessions.record(id).await
    }

    /// Get the event bus for a session, if it is currently open. The bus
    /// is created in `open_session` and removed in `close_session`, so a
    /// session ID that exists on disk but has not been loaded returns
    /// `None`.
    pub async fn get_bus(&self, id: &str) -> Option<Arc<SessionBus>> {
        self.sessions.bus(id).await
    }

    /// Whether the session is in memory, whether a client owns its input and
    /// whether it has work that closing or reopening it would lose.
    pub async fn session_status(&self, session_id: &str) -> SessionActivity {
        // A session that is closing is reported once it closed.
        self.wait_closed(session_id).await;
        let bus = self.get_bus(session_id).await;
        let live = bus.is_some();
        let (turn, work) = if live {
            (
                self.turn_in_progress(session_id).await,
                self.session_work(session_id).await,
            )
        } else {
            (false, rb_ipc::SessionWork::default())
        };
        SessionActivity {
            live,
            held: bus.as_ref().is_some_and(|bus| bus.has_input_owner()),
            busy: live && self.has_running_work(session_id).await,
            clients: bus.map_or(0, |bus| bus.client_count()),
            turn,
            work,
        }
    }

    /// A turn runs in the session: one that holds its slot, or one paused
    /// on an approval the user has not answered, which leaving would void.
    pub(crate) async fn turn_in_progress(&self, session_id: &str) -> bool {
        if self.active_turns.lock().await.contains_key(session_id) {
            return true;
        }
        self.pending_approvals
            .lock()
            .await
            .values()
            .any(|pending| pending.session_id == session_id)
    }

    /// What runs for a live session besides its turn, counted: what ending
    /// the session stops.
    pub(crate) async fn session_work(&self, session_id: &str) -> rb_ipc::SessionWork {
        let count = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
        rb_ipc::SessionWork {
            agents: count(self.spawns.running_background(session_id).len()),
            monitors: count(self.monitors.armed_count(session_id).await),
            jobs: count(
                self.job_snapshot(session_id)
                    .iter()
                    .filter(|job| job.status == rb_schema::job::JobStatus::Running)
                    .count(),
            ),
            teams: count(
                self.team_runtime
                    .teams
                    .read()
                    .await
                    .list_for_session(session_id)
                    .len(),
            ),
        }
    }

    /// A turn in flight, an armed monitor, an async agent or a team. A TUI
    /// that quits leaves its session live with these still going, and
    /// `close_session` or a reopen would tear them down.
    async fn has_running_work(&self, session_id: &str) -> bool {
        if self.active_turns.lock().await.contains_key(session_id) {
            return true;
        }
        self.has_background_work(session_id).await
    }

    /// An armed monitor, an async agent or a team: what outlives a turn.
    pub(crate) async fn has_background_work(&self, session_id: &str) -> bool {
        self.spawns.has_running_background(session_id)
            || self.teams_or_monitors_live(session_id).await
    }

    /// Whether a team or an armed monitor of `session_id` is live: the two
    /// kinds of background work besides jobs and children. The callers that
    /// judge children by their isolation ask about them apart.
    pub(crate) async fn teams_or_monitors_live(&self, session_id: &str) -> bool {
        if !self
            .team_runtime
            .teams
            .read()
            .await
            .list_for_session(session_id)
            .is_empty()
        {
            return true;
        }
        self.monitors.session_has_armed(session_id).await
    }

    /// The refusal for a background child of `session_id` that still works
    /// in the session's own workspace, or `None` when every running child
    /// is isolated. A child working in a copy of the workspace (isolation
    /// "worktree") never touches the files a rewind restores, so it does
    /// not block one; a child working in the session's tree does, and the
    /// message names them, so the caller knows what to cancel.
    /// The names of the background children of `session_id` still working
    /// in the session's own tree, comma-joined: what a code restore in
    /// that tree — a rewind, an apply — has to refuse until they end.
    pub(crate) fn shared_children_running(&self, session_id: &str) -> Option<String> {
        let shared: Vec<String> = self
            .spawns
            .runs_of(session_id)
            .into_iter()
            .filter(|run| run.background && run.outcome.is_none())
            // A child with a worktree marker works in a copy under the
            // data directory; one without works in the session's tree.
            // A copy discarded while its child runs leaves no marker, and
            // blocking then is the safe way round.
            .filter(|run| self.read_worktree_marker(&run.id).is_none())
            .map(|run| {
                if run.alias.is_empty() {
                    run.id
                } else {
                    run.alias
                }
            })
            .collect();
        (!shared.is_empty()).then(|| shared.join(", "))
    }

    pub(crate) async fn shared_child_running(&self, session_id: &str) -> Option<String> {
        self.shared_children_running(session_id).map(|names| {
            format!(
                "a background child working in this session's workspace is still running: {names}. \
                 Cancel it with spawn_cancel, or wait for it to end, then rewind again."
            )
        })
    }

    /// Work in `session_id` that a code restore in a workspace it shares
    /// would race: a running turn, a running job, a child agent still
    /// working or a team member mid-task. An armed monitor and an idle
    /// team do not count: neither is writing the files, and counting them
    /// would refuse another session's restores for as long as they stand.
    pub(crate) async fn workspace_work_running(&self, session_id: &str) -> bool {
        if self.active_turns.lock().await.contains_key(session_id) {
            return true;
        }
        if self
            .job_snapshot(session_id)
            .iter()
            .any(|job| job.status == rb_ipc::JobStatus::Running)
        {
            return true;
        }
        if self.spawns.has_running_background(session_id) {
            return true;
        }
        self.team_runtime
            .teams
            .read()
            .await
            .list_for_session(session_id)
            .iter()
            .any(|team| {
                team.members.values().any(|member| {
                    matches!(
                        member.status,
                        crate::teams::store::TeamMemberStatus::Assigned
                            | crate::teams::store::TeamMemberStatus::Running
                    )
                })
            })
    }

    /// Test-only: insert a synthetic session record so concurrency tests
    /// can run without standing up a real provider. Real production code
    /// goes through `open_session`.
    #[doc(hidden)]
    pub async fn insert_session_for_test(&self, session: SessionRecord) {
        self.store.place(&session);
        self.sessions
            .insert_record(session.id.clone(), Arc::new(Mutex::new(session)))
            .await;
    }

    #[doc(hidden)]
    pub async fn insert_bus_for_test(&self, session_id: &str, bus: Arc<SessionBus>) {
        self.sessions.insert_bus(session_id.to_string(), bus).await;
    }

    /// Test-only: make `provider` the default's provider, so a test
    /// session without a selection of its own talks to a scripted provider.
    #[doc(hidden)]
    pub async fn set_provider_for_test(&self, provider: Arc<dyn Provider>) {
        self.providers.set_default_provider(provider).await;
    }

    /// Test-only: install a permission runtime for a session inserted with
    /// `insert_session_for_test`.
    #[doc(hidden)]
    pub async fn insert_runtime_for_test(&self, session_id: &str, runtime: Arc<SessionRuntime>) {
        runtime.host.bind_lifecycle(&self.lifecycle);
        self.sessions
            .insert_runtime(session_id.to_string(), runtime)
            .await;
    }

    /// Resolve a session's working directory (for project-scoped discovery
    /// like `.rustbucket/skills`). Returns `None` if the session is unknown or has no
    /// recorded working_dir.
    pub(crate) async fn session_cwd(&self, session_id: &str) -> Option<String> {
        let session = self.get_session(session_id).await?;
        let sess = session.lock().await;
        sess.working_dir.clone()
    }
}
