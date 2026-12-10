//! The engine's side of `rb.session` and `rb.inject`: what the Lua bindings
//! of a session VM act on (`script::SessionHost`).
//!
//! Entries and state go to the session store's live state, which a plugin may
//! touch while a turn holds the session's record. The store writes them to
//! the log: a plugin's write schedules that a moment later, so writes in a
//! burst share one append, and closing the session writes what is left. The
//! rest goes through the engine as a user's request of the same kind would.

use crate::Engine;
use crate::script::LuaHost;
use crate::script::api::host::{CompleteRequest, Completed, Notice, SpawnDone, SpawnRun};
use crate::script::{ReadFile, SessionHost};
use futures_util::future::BoxFuture;
use rb_agent::session::store::SessionStore;
use rb_ipc::ServerEvent;
use rb_schema::hook::{Note, NoteSpec};
use rb_schema::session::{PluginEntry, SessionTitle, TitleSource};
use std::collections::HashSet;
use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// How long after a plugin's write the log is appended to. Writes within it
/// share the append.
const FLUSH_AFTER: Duration = Duration::from_millis(250);

pub(crate) struct EngineSessions {
    watch: Arc<crate::vm_watch::VmWatch>,
    store: Arc<SessionStore>,
    /// The daemon's runtime. A VM's callbacks run on a thread of their own
    /// with a runtime of their own, and work the daemon does for them runs on
    /// the daemon's.
    runtime: Option<tokio::runtime::Handle>,
    flushing: Arc<std::sync::Mutex<HashSet<String>>>,
}

impl Engine {
    /// Let the Lua of `host` act on this engine's sessions. Every session VM
    /// is bound once it is built.
    pub(crate) fn bind_session_api(&self, host: &LuaHost, session_id: &str) {
        host.set_vm_session(session_id);
        host.bind_session_host(Arc::new(EngineSessions {
            watch: self.vm_watch.clone(),
            store: self.store.clone(),
            runtime: tokio::runtime::Handle::try_current().ok(),
            flushing: Arc::default(),
        }));
    }
}

fn seconds(time: SystemTime) -> (f64, i64) {
    match time.duration_since(UNIX_EPOCH) {
        Ok(after) => (
            after.as_secs_f64(),
            i64::try_from(after.as_nanos()).unwrap_or(i64::MAX),
        ),
        Err(before) => {
            let before = before.duration();
            (
                -before.as_secs_f64(),
                i64::try_from(before.as_nanos()).map_or(i64::MIN, |n| -n),
            )
        }
    }
}

impl EngineSessions {
    fn engine(&self) -> Result<Arc<Engine>, String> {
        self.watch
            .engine()
            .ok_or_else(|| "the daemon is shutting down".to_string())
    }

    /// Run `work` on the daemon's runtime and wait for it there, so the
    /// engine's own tasks never run on the VM's thread. The work goes on if
    /// the callback that asked is cancelled: a rewind half done is worse than
    /// one finished.
    fn on_daemon<T: Send + 'static>(
        &self,
        work: impl Future<Output = Result<T, String>> + Send + 'static,
    ) -> BoxFuture<'static, Result<T, String>> {
        let operation = self
            .engine()
            .and_then(|engine| engine.admit_operation().map_err(|e| e.to_string()));
        let operation = match operation {
            Ok(operation) => operation,
            Err(error) => return Box::pin(async move { Err(error) }),
        };
        let work = operation.run(work);
        match &self.runtime {
            Some(runtime) => {
                let join = runtime.spawn(work);
                Box::pin(async move { join.await.map_err(|e| e.to_string())? })
            }
            None => Box::pin(work),
        }
    }

    /// Run `work` on the daemon's runtime, and hand back what it returns.
    /// Unlike [`EngineSessions::on_daemon`] it is no promise that the work
    /// goes on when the caller gives up: the caller's guard stops it.
    fn spawn_work<T: Send + 'static>(
        &self,
        work: impl Future<Output = Result<T, String>> + Send + 'static,
    ) -> BoxFuture<'static, Result<T, String>> {
        let operation = self
            .engine()
            .and_then(|engine| engine.admit_operation().map_err(|e| e.to_string()));
        let operation = match operation {
            Ok(operation) => operation,
            Err(error) => return Box::pin(async move { Err(error) }),
        };
        let work = operation.run(work);
        match &self.runtime {
            Some(runtime) => {
                let join = runtime.spawn(work);
                Box::pin(async move { join.await.map_err(|e| e.to_string())? })
            }
            None => Box::pin(work),
        }
    }

    /// Have the store append the session's new entries shortly.
    fn flush_soon(&self, session: &str, operation: crate::handoff::Operation) {
        let Some(runtime) = &self.runtime else {
            return;
        };
        if !lock(&self.flushing).insert(session.to_string()) {
            return;
        }
        let store = self.store.clone();
        let flushing = self.flushing.clone();
        let session = session.to_string();
        runtime.spawn(async move {
            let _operation = operation;
            tokio::time::sleep(FLUSH_AFTER).await;
            lock(&flushing).remove(&session);
            if let Err(e) = store.flush_entries(&session).await {
                tracing::warn!(session_id = %session, error = %e, "plugin entries were not saved");
            }
        });
    }
}

#[cfg(test)]
mod handoff_tests;

fn lock<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

impl SessionHost for EngineSessions {
    fn development(
        &self,
        session: &str,
        op: crate::development::DevelopmentOp,
    ) -> BoxFuture<'static, Result<rb_ipc::development::DevelopmentStatus, String>> {
        let engine = self.engine();
        let session = session.to_string();
        Box::pin(async move {
            engine?
                .run_development(&session, op)
                .await
                .map_err(|e| format!("{e:#}"))
        })
    }

    fn repo_programs_off(&self, session: &str) -> bool {
        // Whatever cannot be told is answered with the guard on: it costs a
        // git call its repository's own programs, never the other way.
        let Ok(engine) = self.engine() else {
            return true;
        };
        let Some(runtimes) = engine.sessions.try_runtimes() else {
            return true;
        };
        runtimes
            .get(session)
            .is_none_or(|runtime| !runtime.engine.mode_runs_repo_programs(&runtime.mode_now()))
    }

    fn root_session(&self, session: &str) -> String {
        self.store.root_session(session)
    }

    fn entries(&self, session: &str) -> Vec<PluginEntry> {
        self.store.entries(session)
    }

    fn append(
        &self,
        session: &str,
        owner: &str,
        kind: &str,
        data: serde_json::Value,
    ) -> Result<(), String> {
        let operation = self
            .engine()?
            .admit_operation()
            .map_err(|e| e.to_string())?;
        self.store
            .append_entry(session, owner, kind, data)
            .map_err(|e| e.to_string())?;
        self.flush_soon(session, operation);
        Ok(())
    }

    fn state_get(&self, session: &str, owner: &str, key: &str) -> Option<serde_json::Value> {
        self.store
            .with_entries(session, |live| live.state(owner, key).cloned())
            .ok()
            .flatten()
    }

    fn state_set(
        &self,
        session: &str,
        owner: &str,
        key: &str,
        value: serde_json::Value,
    ) -> Result<(), String> {
        let operation = self
            .engine()?
            .admit_operation()
            .map_err(|e| e.to_string())?;
        self.store
            .edit_entries(session, |live| live.set_state(owner, key, value))
            .map_err(|e| e.to_string())?;
        self.flush_soon(session, operation);
        Ok(())
    }

    fn transcript(&self, session: &str) -> BoxFuture<'static, Result<serde_json::Value, String>> {
        let store = self.store.clone();
        let session = session.to_string();
        self.on_daemon(async move {
            let record = store.peek(&session).await.map_err(|e| format!("{e:#}"))?;
            Ok(rb_agent::session::export::transcript_json(&record))
        })
    }

    fn health_report(
        &self,
        session: &str,
    ) -> BoxFuture<'static, Result<serde_json::Value, String>> {
        let engine = self.engine();
        let session = session.to_string();
        self.on_daemon(async move { Ok(engine?.health_report(&session).await) })
    }

    fn read_files(&self, session: &str) -> BoxFuture<'static, Result<Vec<ReadFile>, String>> {
        let engine = self.engine();
        let session = session.to_string();
        self.on_daemon(async move {
            let runtime = engine?
                .get_runtime(&session)
                .await
                .ok_or_else(|| format!("session {session} is not open"))?;
            let Some(cache) = runtime.tool_state.get::<rb_tools::ReadCache>() else {
                return Ok(Vec::new());
            };
            let mut files: Vec<ReadFile> = cache
                .lock()
                .await
                .iter()
                .map(|(path, record)| {
                    let (mtime, mtime_ns) = seconds(record.mtime);
                    ReadFile {
                        path: path.to_string_lossy().into_owned(),
                        read_at: seconds(record.read_at).0,
                        mtime,
                        mtime_ns,
                        sha256: record.sha256.iter().map(|b| format!("{b:02x}")).collect(),
                        bytes: record.bytes,
                    }
                })
                .collect();
            files.sort_by(|a, b| a.path.cmp(&b.path));
            Ok(files)
        })
    }

    fn set_title(
        &self,
        session: &str,
        owner: &str,
        text: &str,
    ) -> BoxFuture<'static, Result<bool, String>> {
        let engine = self.engine();
        let (session, owner, text) = (session.to_string(), owner.to_string(), text.to_string());
        self.on_daemon(async move {
            let engine = engine?;
            let kept = engine
                .store
                .set_title(&session, SessionTitle::auto(text))
                .await
                .map_err(|e| format!("{e:#}"))?;
            if kept.source == TitleSource::User {
                tracing::warn!(
                    session_id = %session,
                    plugin = %owner,
                    "a title from {owner} was ignored: the user named the session"
                );
                return Ok(false);
            }
            if let Some(bus) = engine.get_bus(&session).await {
                bus.send(ServerEvent::SessionRenamed {
                    session_id: session.clone(),
                    title: kept.text,
                });
            }
            Ok(true)
        })
    }

    fn rewind(&self, session: &str, keep: usize) -> BoxFuture<'static, Result<(), String>> {
        let engine = self.engine();
        let session = session.to_string();
        self.on_daemon(async move {
            engine?
                .rewind_to_count(&session, keep)
                .await
                .map_err(|e| format!("{e:#}"))
        })
    }

    fn queue_note(
        &self,
        session: &str,
        source: &str,
        note: NoteSpec,
        wake: bool,
    ) -> Result<(), String> {
        let engine = self.engine()?;
        let operation = engine.admit_operation().map_err(|e| e.to_string())?;
        engine
            .inject_queue(session)
            .push(Note::from_source(source, note), wake);
        if wake {
            engine
                .attention
                .fire(session, crate::attention::WaitEvent::Notice);
            let Some(runtime) = &self.runtime else {
                return Err("the daemon has no runtime to wake the session on".to_string());
            };
            let session = session.to_string();
            // Queue persistence belongs to this operation; waking is a new
            // turn and must still respect the fence.
            runtime.spawn(async move {
                let _operation = operation;
                engine.try_drain_wakes(&session).await
            });
        }
        Ok(())
    }

    fn emit(
        &self,
        session: &str,
        plugin: &str,
        name: &str,
        payload: serde_json::Value,
    ) -> Result<(), String> {
        let engine = self.engine()?;
        let _operation = engine.admit_operation().map_err(|e| e.to_string())?;
        engine.emit_plugin_payload(session, plugin, name, payload)
    }

    fn notify(&self, session: &str, source: &str, notice: Notice) -> Result<(), String> {
        let engine = self.engine()?;
        let _operation = engine.admit_operation().map_err(|e| e.to_string())?;
        engine.notify_plugin(session, source, notice);
        Ok(())
    }

    fn complete(
        &self,
        session: &str,
        owner: &str,
        request: CompleteRequest,
    ) -> BoxFuture<'static, Result<Completed, String>> {
        let engine = self.engine();
        let (session, owner) = (session.to_string(), owner.to_string());
        // The request runs as a task of the daemon's, and ends with the
        // callback that asked: a callback that was cancelled drops this
        // future, and the guard stops the request.
        let cancel = tokio_util::sync::CancellationToken::new();
        let guard = cancel.clone().drop_guard();
        let work = async move {
            let engine = engine?;
            tokio::select! {
                biased;
                () = cancel.cancelled() => Err("rb.Cancelled".to_string()),
                done = engine.plugin_complete(&session, &owner, request) => done,
            }
        };
        let task = self.spawn_work(work);
        Box::pin(async move {
            let _guard = guard;
            task.await
        })
    }

    fn spawn_run(
        &self,
        session: &str,
        run: SpawnRun,
    ) -> BoxFuture<'static, Result<SpawnDone, String>> {
        let engine = self.engine();
        let session = session.to_string();
        let cancel = tokio_util::sync::CancellationToken::new();
        let guard = cancel.clone().drop_guard();
        let work = async move { engine?.spawn_for_script(&session, run, cancel).await };
        let task = self.spawn_work(work);
        Box::pin(async move {
            // Dropped, the future cancels the child it started.
            let _guard = guard;
            task.await
        })
    }

    fn permission_rules(
        &self,
        session: &str,
    ) -> BoxFuture<'static, Result<serde_json::Value, String>> {
        let engine = match self.engine() {
            Ok(engine) => engine,
            Err(e) => return Box::pin(async move { Err(e) }),
        };
        let session = session.to_string();
        self.on_daemon(async move {
            engine
                .permission_rules(&session)
                .await
                .map_err(|e| format!("{e:#}"))
        })
    }

    fn prune_permission_rule(
        &self,
        session: &str,
        id: &str,
    ) -> BoxFuture<'static, Result<bool, String>> {
        let engine = match self.engine() {
            Ok(engine) => engine,
            Err(e) => return Box::pin(async move { Err(e) }),
        };
        let (session, id) = (session.to_string(), id.to_string());
        self.on_daemon(async move {
            engine
                .prune_permission_rule(&session, &id)
                .await
                .map_err(|e| format!("{e:#}"))
        })
    }

    fn prompt_report(
        &self,
        session: &str,
        agent: Option<String>,
    ) -> BoxFuture<'static, Result<serde_json::Value, String>> {
        let engine = match self.engine() {
            Ok(engine) => engine,
            Err(e) => return Box::pin(async move { Err(e) }),
        };
        let session = session.to_string();
        self.on_daemon(async move {
            let report = engine
                .prompt_report(&session, agent)
                .await
                .map_err(|e| e.to_string())?;
            serde_json::to_value(report).map_err(|e| e.to_string())
        })
    }
}
