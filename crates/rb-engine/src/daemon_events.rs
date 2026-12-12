//! The engine's side of the daemon VM (plugins 7.3, A15, `lua-api.md` 3.4):
//! the events it tells the VM's handlers, the sessions it lets `rb.sessions`
//! read, and `ReloadDaemonScripts`.
//!
//! An event is passive. The engine hands it to the VM and goes on: a handler
//! that is slow or broken holds up no session and no turn.

use crate::Engine;
use crate::script::LuaHost;
use crate::script::daemon_vm::DaemonVm;
use crate::script::{DaemonSessions, ListedSession};
use anyhow::{Result, anyhow};
use futures_util::future::BoxFuture;
use rb_agent::host::SessionHandle;
use rb_agent::session::SessionRecord;
use rb_agent::session::index::SessionFilter;
use rb_ipc::{ServerEvent, SessionSummary};
use rb_schema::hook::TurnOrigin;
use rb_schema::hook::{
    ApprovalItemCtx, ApprovalPendingCtx, DaemonEvent, DaemonStartCtx, DaemonStopCtx,
    DaemonStopReason, PluginUnloadCtx, SessionClosedCtx, SessionDeleteReason, SessionDeletedCtx,
    SessionOpenedCtx, TurnFinishedCtx,
};
use rb_schema::session::{SessionInfo, SessionOrigin};
use std::sync::Arc;

/// How long a reload waits for the old VM's `plugin.unload` handlers before it
/// swaps anyway. A handler that never returns would keep the daemon on stale
/// scripts for ever.
const UNLOAD_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

/// How long daemon shutdown waits for the `daemon.stop` handlers.
const STOP_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

impl Engine {
    /// The daemon VM now. A reload replaces it, so hold the result only as
    /// long as one piece of work needs it.
    pub(crate) fn daemon_vm(&self) -> Arc<DaemonVm> {
        self.daemon_vm
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Tell the daemon VM's handlers `event`. Nothing happens outside a tokio
    /// runtime: the handlers run on one.
    pub(crate) fn fire_daemon(&self, event: DaemonEvent, ctx: &impl serde::Serialize) {
        if tokio::runtime::Handle::try_current().is_ok() {
            self.daemon_vm().fire(event, ctx);
        }
    }

    /// Wait until the daemon VM's handlers fired so far have run.
    pub async fn settle_daemon_events(&self) {
        self.daemon_vm().settle().await;
    }

    /// How many interactive clients are attached to `session_id`: a terminal
    /// UI or another client with a person at it, not a headless run. Zero
    /// for a session the daemon has not open.
    pub async fn session_clients(&self, session_id: &str) -> u32 {
        match self.get_bus(session_id).await {
            Some(bus) => bus.interactive_clients(),
            None => 0,
        }
    }

    /// The origin of a turn as a daemon handler hears it. A turn a client
    /// started is of the kind of client that opened the session: the plain
    /// `Client` origin of the turn loop becomes `Tui` or `Headless` here.
    pub(crate) fn turn_origin(&self, session_id: &str, origin: TurnOrigin) -> TurnOrigin {
        if origin != TurnOrigin::Client {
            return origin;
        }
        match self.sessions.origin(session_id) {
            SessionOrigin::Tui => TurnOrigin::Tui,
            SessionOrigin::Headless => TurnOrigin::Headless,
            SessionOrigin::Client => TurnOrigin::Client,
            SessionOrigin::Child => TurnOrigin::Child,
        }
    }

    /// `session.opened` for a session of the given origin.
    pub(crate) fn announce_session_opened(
        &self,
        session_id: &str,
        cwd: &str,
        origin: SessionOrigin,
    ) {
        self.sessions.note_origin(session_id, origin);
        self.fire_daemon(
            DaemonEvent::SessionOpened,
            &SessionOpenedCtx {
                session_id: session_id.to_string(),
                cwd: cwd.to_string(),
                origin,
            },
        );
    }

    /// `session.closed`.
    pub(crate) fn announce_session_closed(&self, session_id: &str) {
        self.sessions.forget_origin(session_id);
        self.fire_daemon(
            DaemonEvent::SessionClosed,
            &SessionClosedCtx {
                session_id: session_id.to_string(),
            },
        );
    }

    /// `session.deleted`: the session is gone from disk.
    pub(crate) fn announce_session_deleted(&self, session_id: &str, reason: SessionDeleteReason) {
        self.fire_daemon(
            DaemonEvent::SessionDeleted,
            &SessionDeletedCtx {
                session_id: session_id.to_string(),
                reason,
            },
        );
    }

    /// `approval.pending`: the calls of `items` wait for someone to answer.
    /// Each item comes with the id of the `tool_use` it is about.
    pub(crate) async fn announce_approval_pending(
        &self,
        session_id: &str,
        items: &[(String, rb_ipc::BatchApprovalItem)],
    ) {
        if items.is_empty() {
            return;
        }
        let tools = self.tools();
        let items = items
            .iter()
            .map(|(tool_use_id, item)| ApprovalItemCtx {
                tool_use_id: tool_use_id.clone(),
                tool: item.tool_name.clone(),
                input: item.args.clone(),
                reason: item.reason.clone(),
                category: tools
                    .get(&item.tool_name)
                    .map_or("other", |tool| category_label(tool.descriptor().category))
                    .to_string(),
            })
            .collect();
        let clients = self.session_clients(session_id).await;
        self.fire_daemon(
            DaemonEvent::ApprovalPending,
            &ApprovalPendingCtx {
                session_id: session_id.to_string(),
                items,
                clients,
            },
        );
    }

    /// `turn.finished`: the turn `turn_id` is over, and `result` is how.
    pub(crate) async fn announce_turn_finished(
        &self,
        session_id: &str,
        turn_id: &str,
        result: &rb_ipc::stream::TurnResult,
        origin: TurnOrigin,
    ) {
        use rb_ipc::stream::ResultSubtype;
        let stop_reason = match (result.subtype, result.failure_kind) {
            (ResultSubtype::Success, _) => "end_turn".to_string(),
            (ResultSubtype::Cancelled, _) => "cancelled".to_string(),
            (ResultSubtype::Error, Some(kind)) => kind.as_str().to_string(),
            (ResultSubtype::Error, None) => "error".to_string(),
        };
        // The turn's tools may have changed the work tree since the last read.
        self.git_watches.poke(session_id);
        let clients = self.session_clients(session_id).await;
        self.fire_daemon(
            DaemonEvent::TurnFinished,
            &TurnFinishedCtx {
                session_id: session_id.to_string(),
                turn_id: turn_id.to_string(),
                stop_reason,
                duration_ms: result.duration_ms,
                origin: self.turn_origin(session_id, origin),
                clients,
            },
        );
    }

    /// Say the daemon is up: `daemon.start`, once the daemon VM has loaded.
    /// `version` is the build the daemon runs. The daemon's server calls it
    /// when it begins to serve, and a reload calls it for the new VM.
    pub async fn announce_daemon_start(self: &Arc<Self>, version: &str) {
        // The VM's bindings reach the engine through the handle the watchdog
        // keeps.
        self.adopt_vm_watch();
        *self
            .daemon_version
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(version.to_string());
        self.watch_daemon_vm();
        // Copies of isolated children a crash or a failed start left with
        // no session go now, off the start path: the sweep only does git
        // calls and its own warnings.
        {
            let engine = Arc::clone(self);
            tokio::spawn(async move {
                engine.sweep_worktree_markers().await;
            });
        }
        self.fire_daemon(
            DaemonEvent::DaemonStart,
            &DaemonStartCtx {
                version: version.to_string(),
                data_dir: self.paths.data_dir.to_string_lossy().into_owned(),
            },
        );
    }

    /// Watch the daemon VM: when the watchdog declares it dead (a handler
    /// never came back from a C function), build a fresh one from the files
    /// on disk and swap it in, as a reload does. The dead VM stays when the
    /// files do not load, or when too many stuck threads pile up.
    pub(crate) fn watch_daemon_vm(self: &Arc<Self>) {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let engine = Arc::downgrade(self);
        self.daemon_vm().host().on_dead(move |death| {
            let Some(engine) = engine.upgrade() else {
                return;
            };
            let what = death.summary();
            runtime.spawn(async move { engine.replace_dead_daemon_vm(&what).await });
        });
    }

    /// Give the daemon a fresh VM when the one it runs is dead. `what` says
    /// what happened to it.
    async fn replace_dead_daemon_vm(self: &Arc<Self>, what: &str) {
        let Ok(_operation) = self.admit_operation() else {
            return;
        };
        let _reloading = self.daemon_reload.lock().await;
        // A reload that held the lock first may have replaced it already.
        if !self.daemon_vm().host().is_dead() {
            return;
        }
        let stuck = rb_lua::actor::watchdog::stuck_threads();
        if stuck > crate::vm_watch::MAX_STUCK_VMS {
            tracing::error!(
                "the daemon's Lua {what}. {stuck} Lua threads are stuck in this daemon, so no \
                 fresh one starts: restart the daemon."
            );
            return;
        }
        // Nothing keeps the dead VM here: it is the only way back, and the
        // files it loaded are the ones boot accepted, errors and all.
        match self.swap_daemon_vm().await {
            Ok(_) => tracing::warn!(
                "the daemon's Lua {what}. That handler failed, and the daemon now runs a fresh \
                 copy of its scripts."
            ),
            Err(error) => tracing::error!(
                "the daemon's Lua {what}, and a fresh copy could not be built: {error}"
            ),
        }
    }

    /// Say the daemon is going down: `daemon.stop`, and wait for its
    /// handlers, so a bridge can say goodbye before the process ends.
    pub async fn announce_daemon_stop(&self) {
        self.fire_daemon(
            DaemonEvent::DaemonStop,
            &DaemonStopCtx {
                reason: DaemonStopReason::Shutdown,
            },
        );
        let vm = self.daemon_vm();
        if tokio::time::timeout(STOP_WAIT, vm.settle()).await.is_err() {
            tracing::warn!("a daemon.stop handler did not finish; the daemon stops anyway");
        }
    }

    /// The version `daemon.start` last told, or this crate's own.
    fn announced_version(&self) -> String {
        self.daemon_version
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string())
    }

    /// Build the daemon VM again from the files on disk and swap it in
    /// (`ReloadDaemonScripts`, plugins 10.1). The new VM loads beside the old
    /// one, and replaces it however its files and plugins loaded, as a start
    /// would (a VM that cannot be built keeps the old one). The old VM's handlers
    /// hear `plugin.unload` first, so a daemon half that holds a port or a
    /// child process lets go before the new one takes it, and the new VM
    /// hears `daemon.start`.
    ///
    /// Sessions are untouched, except that the providers they talk to are
    /// built again from what the new VM declared. A changed `default_model`
    /// reaches the next daemon start: the provider a new session opens on is
    /// settled at boot.
    pub async fn reload_daemon_scripts(self: &Arc<Self>) -> Result<Vec<ServerEvent>> {
        let _operation = self.admit_operation()?;
        let _reloading = self.daemon_reload.lock().await;
        self.swap_daemon_vm().await
    }

    /// The body of a reload, with `daemon_reload` held. The new VM is applied
    /// whatever its files and plugins got wrong ([`DaemonVm::problems`]), as
    /// a start would load it. Only a VM that cannot be built keeps the old one.
    pub(crate) async fn swap_daemon_vm(self: &Arc<Self>) -> Result<Vec<ServerEvent>> {
        self.adopt_vm_watch();
        let paths = self.paths.clone();
        let bundled = self.bundled_plugins.clone();
        let dirs = self.daemon_plugin_dirs.clone();
        let exec = self.exec.clone();
        let lifecycle = self.lifecycle.clone();
        let built = tokio::task::spawn_blocking(move || {
            DaemonVm::build_bound(&paths, &bundled, &dirs, &exec, &lifecycle)
        })
        .await
        .map_err(|e| anyhow!("the daemon scripts could not be built: {e}"))??;
        let problems = built.problems();
        let set_errors = built.set_errors();
        for problem in problems.iter().chain(&set_errors) {
            tracing::warn!("the new daemon VM loaded with a problem: {problem}");
        }
        built.start_timers();
        self.bind_daemon_api(built.host());

        // The old VM says goodbye first.
        let old = self.daemon_vm();
        // A dead VM runs no handler, so there is nothing to wait for.
        if !old.host().is_dead() {
            old.fire(
                DaemonEvent::PluginUnload,
                &PluginUnloadCtx {
                    reason: DaemonStopReason::Reload,
                },
            );
            if tokio::time::timeout(UNLOAD_WAIT, old.settle())
                .await
                .is_err()
            {
                tracing::warn!("a plugin.unload handler did not finish; the reload goes on");
            }
        }

        // Then everything that came from the old VM's evaluation changes
        // hands together.
        let built = Arc::new(built);
        let load = built.provider_load();
        let settings = self.settings.repatched(load).await;
        let catalog = crate::providers::build_catalog(load, &settings.models_source(&self.paths));
        self.settings.replace(settings).await;
        let catalog = self.providers.prepare_declared(catalog).await;
        self.providers
            .replace_declared(load.providers.clone(), catalog);
        *self.daemon_vm.write().unwrap_or_else(|e| e.into_inner()) = built.clone();
        self.providers.reload_registry().await;
        self.providers.bump_usage_epoch();
        self.rebuild_provider_slots().await;
        self.reload_default_provider().await;
        drop(old);

        self.watch_daemon_vm();
        built.fire(
            DaemonEvent::DaemonStart,
            &DaemonStartCtx {
                version: self.announced_version(),
                data_dir: self.paths.data_dir.to_string_lossy().into_owned(),
            },
        );
        Ok(vec![ServerEvent::DaemonScriptsReloaded {
            plugins: built.plugin_infos(),
            problems: problems.into_iter().chain(set_errors).collect(),
        }])
    }

    /// Let the Lua of `host`, the daemon VM, read this engine's sessions.
    pub(crate) fn bind_daemon_api(&self, host: &LuaHost) {
        host.bind_lifecycle(&self.lifecycle);
        bind_daemon_sessions(host, self.vm_watch.clone());
    }

    /// One session as `rb.sessions.info` reports it. `None` when no session
    /// has the id.
    pub async fn session_info(&self, session_id: &str) -> Result<Option<SessionInfo>> {
        // A turn in flight holds the record, and a report must not wait for
        // it: the copy on disk stands in, as of the last save.
        let live = self.get_session(session_id).await;
        let record = match live.as_ref().and_then(|handle| handle.try_lock().ok()) {
            Some(record) => Some(record.clone()),
            None => match self.store.peek(session_id).await {
                Ok(record) => Some(record),
                Err(_) if live.is_none() => None,
                Err(error) => return Err(error),
            },
        };
        let Some(record) = record else {
            return Ok(None);
        };
        let runtime = self.get_runtime(session_id).await;
        let (provider, model) = if live.is_some() {
            self.session_selection(session_id).await
        } else {
            (record.provider_name.clone(), record.model_name.clone())
        };
        let cwd = record.working_dir.clone().unwrap_or_default();
        let mode = match &runtime {
            Some(runtime) => runtime.current_mode().await,
            None => String::new(),
        };
        let root_session_id = self.root_session_of(&record).await;
        Ok(Some(SessionInfo {
            id: record.id.clone(),
            title: record.title.as_ref().map(|title| title.text.clone()),
            title_source: record.title.as_ref().map(|title| title.source),
            project_root: crate::hooks::project_root(std::path::Path::new(&cwd)),
            cwd,
            context_window: self.model_catalog().context_window(&provider, &model),
            provider,
            model,
            effort: record.reasoning_effort,
            mode,
            agent: runtime
                .as_ref()
                .and_then(|runtime| runtime.lead_agent())
                .map(|agent| agent.name),
            parent_session_id: record.parent_id.clone(),
            root_session_id,
            created_at: record.created_at,
            updated_at: record.updated_at,
            usage: record.usage_total.clone(),
            context_tokens: record.last_context_tokens,
            message_count: record.messages.len(),
            trusted: runtime
                .as_ref()
                .is_some_and(|runtime| runtime.plugins.trust.allows()),
            clients: self.session_clients(session_id).await,
            active: live.is_some(),
        }))
    }

    /// The sessions `rb.sessions.list` reports: those a client may resume,
    /// and those the daemon has open that nothing was written to yet, newest
    /// first. `cwd` keeps the sessions of one directory, `active` those the
    /// daemon has open or those it has not.
    pub(crate) async fn listed_sessions(
        &self,
        cwd: Option<String>,
        active: Option<bool>,
    ) -> Result<Vec<ListedSession>> {
        let filter = SessionFilter {
            directory: cwd,
            ..SessionFilter::default()
        };
        let mut rows = Vec::new();
        for summary in self.list_sessions(&filter).await? {
            let live = self.get_session(&summary.id).await.is_some();
            rows.push(ListedSession {
                summary,
                active: live,
            });
        }
        // A session a client just opened is not on the list yet: the list
        // keeps sessions with a message.
        let directory = filter
            .directory
            .as_deref()
            .map(rb_agent::session::layout::canonical_dir);
        let handles: Vec<(String, SessionHandle)> = self
            .sessions
            .records()
            .await
            .iter()
            .map(|(id, handle)| (id.clone(), handle.clone()))
            .collect();
        for (id, handle) in handles {
            // A busy record must not hide a newly opened, still-empty session.
            let record = match handle.try_lock().map(|record| record.clone()) {
                Ok(record) => record,
                Err(_) => self.store.peek(&id).await?,
            };
            let dir = record
                .working_dir
                .as_deref()
                .map(|dir| dir.trim_end_matches('/'));
            let wanted = directory
                .as_deref()
                .map(|dir| dir.trim_end_matches('/'))
                .is_none_or(|wanted| Some(wanted) == dir);
            if record.parent_id.is_some()
                || !wanted
                || rows.iter().any(|row| row.summary.id == record.id)
            {
                continue;
            }
            rows.push(ListedSession {
                summary: SessionSummary {
                    clients: self.session_clients(&record.id).await,
                    id: record.id.clone(),
                    created_at: record.created_at,
                    updated_at: record.updated_at,
                    provider_name: record.provider_name.clone(),
                    model_name: record.model_name.clone(),
                    working_dir: record.working_dir.clone(),
                    message_count: record.messages.len(),
                    title: record.title.clone(),
                    first_prompt: String::new(),
                    preview: String::new(),
                    parent_id: None,
                    forked_from: record
                        .lineage
                        .as_ref()
                        .map(|lineage| lineage.parent_session_id.clone()),
                    copied_turns: record
                        .lineage
                        .as_ref()
                        .and_then(|lineage| lineage.copied_turns),
                    checkout: record.checkout.clone(),
                },
                active: true,
            });
        }
        rows.retain(|row| active.is_none_or(|active| row.active == active));
        rows.sort_by(|a, b| b.summary.updated_at.cmp(&a.summary.updated_at));
        Ok(rows)
    }

    /// The top-level session of the tree `record` is in: its own id at top
    /// level, else the first ancestor with no parent. A parent that cannot
    /// be read ends the walk.
    async fn root_session_of(&self, record: &SessionRecord) -> String {
        let mut id = record.id.clone();
        let mut parent = record.parent_id.clone();
        // A tree is a few levels deep. The bound keeps a damaged record that
        // names itself from looping.
        for _ in 0..16 {
            let Some(next) = parent else { break };
            id = next;
            parent = match self.get_session(&id).await {
                Some(handle) => handle.try_lock().ok().and_then(|r| r.parent_id.clone()),
                None => self
                    .store
                    .load(&id)
                    .await
                    .ok()
                    .and_then(|record| record.parent_id),
            };
        }
        id
    }
}

fn category_label(category: rb_tools::ToolCategory) -> &'static str {
    use rb_tools::ToolCategory;
    match category {
        ToolCategory::Read => "read",
        ToolCategory::Write => "write",
        ToolCategory::Execute => "execute",
        ToolCategory::Network => "network",
        ToolCategory::Other => "other",
    }
}

/// Let the daemon VM `host` read the sessions of the engine `watch` reaches.
/// The engine is not an `Arc` yet when boot builds the VM: the handle finds
/// it once something holds it in one.
pub(crate) fn bind_daemon_sessions(host: &LuaHost, watch: Arc<crate::vm_watch::VmWatch>) {
    host.bind_daemon_sessions(Arc::new(EngineDaemonSessions { watch }));
}

/// What the daemon VM's `rb.sessions` reads the engine through.
struct EngineDaemonSessions {
    watch: Arc<crate::vm_watch::VmWatch>,
}

impl EngineDaemonSessions {
    fn engine(&self) -> Result<Arc<Engine>, String> {
        self.watch
            .engine()
            .ok_or_else(|| "the daemon is shutting down".to_string())
    }
}

impl DaemonSessions for EngineDaemonSessions {
    fn list(
        &self,
        cwd: Option<String>,
        active: Option<bool>,
    ) -> BoxFuture<'static, Result<Vec<ListedSession>, String>> {
        let engine = self.engine();
        Box::pin(async move {
            let engine = engine?;
            engine
                .listed_sessions(cwd, active)
                .await
                .map_err(|e| e.to_string())
        })
    }

    fn info(&self, id: &str) -> BoxFuture<'static, Result<Option<SessionInfo>, String>> {
        let engine = self.engine();
        let id = id.to_string();
        Box::pin(async move { engine?.session_info(&id).await.map_err(|e| e.to_string()) })
    }
}
