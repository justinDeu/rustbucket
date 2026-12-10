//! A session whose Lua VM died gets a fresh one at once (plugins 8.3). A VM
//! dies when the watchdog gives up on a callback stuck in a C function, or
//! when a host function panics in it.
//!
//! The dead VM's pending callbacks have failed by their kind's policy
//! already. A stuck thread is left to end on its own. The engine tells the
//! session's clients which callback hung and rebuilds the session's runtime
//! through the reload path, unless too many stuck threads pile up in the
//! daemon: then it asks the user to restart it. The dead host hands over to
//! the fresh one, so the turn that was running and the session's child
//! agents, which still hold the dead host, run their later hooks on the
//! fresh VM.

use crate::engine_ref::WeakEngine;
use crate::*;
use std::collections::HashSet;
use std::sync::OnceLock;

/// How many stuck VM threads a daemon carries before it stops building new
/// VMs for sessions whose VM died.
pub(crate) const MAX_STUCK_VMS: usize = 4;

#[derive(Default)]
pub(crate) struct VmWatch {
    /// The engine, once something holds it in an `Arc`. The watchdog's
    /// handler needs it to rebuild a runtime.
    engine: OnceLock<WeakEngine>,
    /// Sessions whose VM is being replaced now.
    replacing: std::sync::Mutex<HashSet<String>>,
}

impl VmWatch {
    /// The engine the watchdog and the VM's bindings act on, while it lives.
    /// `None` until something holds the engine in an `Arc` and says so
    /// ([`Engine::adopt_vm_watch`]).
    pub(crate) fn engine(&self) -> Option<Arc<Engine>> {
        self.engine.get().and_then(WeakEngine::upgrade)
    }
}

impl Engine {
    /// Let the watchdog's handler reach this engine.
    pub(crate) fn adopt_vm_watch(self: &Arc<Self>) {
        let _ = self.vm_watch.engine.get_or_init(|| WeakEngine::new(self));
        self.inbox.adopt(self);
    }

    /// Watch the VM of `runtime`, the runtime of `session_id`: when the
    /// watchdog declares it dead, the session is told and gets a fresh one.
    pub(crate) fn watch_vm(&self, session_id: &str, runtime: &SessionRuntime) {
        runtime.host.bind_lifecycle(&self.lifecycle);
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let watch = self.vm_watch.clone();
        let session = session_id.to_string();
        runtime.host.on_dead(move |death| {
            let Some(engine) = watch.engine.get().and_then(WeakEngine::upgrade) else {
                // Nothing has run a turn yet: the next turn replaces it.
                return;
            };
            let session = session.clone();
            let what = death.summary();
            handle.spawn(async move {
                engine.replace_dead_vm(&session, Some(&what)).await;
            });
        });
    }

    /// Give `session_id` a fresh VM when the one it runs is dead. `what`
    /// says what happened to it ("stopped responding while running ..."),
    /// when known.
    pub(crate) async fn replace_dead_vm(&self, session_id: &str, what: Option<&str>) {
        let Ok(_operation) = self.admit_operation() else {
            return;
        };
        let Some(runtime) = self.get_runtime(session_id).await else {
            return;
        };
        if !runtime.host.is_dead() {
            return;
        }
        if !lock_set(&self.vm_watch.replacing).insert(session_id.to_string()) {
            return;
        }
        let bus = self.get_bus(session_id).await;
        let notify = |message: String| {
            tracing::warn!(session_id, "{message}");
            if let Some(bus) = &bus {
                bus.send(ServerEvent::Error {
                    message,
                    code: None,
                });
            }
        };
        let what = what
            .map(|what| format!(" {what}"))
            .unwrap_or_else(|| " stopped responding".to_string());
        let stuck = rb_lua::actor::watchdog::stuck_threads();
        if stuck > MAX_STUCK_VMS {
            notify(format!(
                "The session's Lua{what}. {stuck} Lua threads are stuck in \
                 this daemon, so no fresh one starts: restart the daemon."
            ));
        } else {
            match self.rebuild_dead_runtime(session_id, &runtime).await {
                Ok(events) => {
                    notify(format!(
                        "The session's Lua{what}. That handler failed, and the session now runs \
                         a fresh copy of your config."
                    ));
                    if let Some(bus) = &bus {
                        for event in events {
                            bus.send(event);
                        }
                    }
                }
                Err(error) => notify(format!(
                    "The session's Lua{what}, and a fresh copy could not be built: {error}"
                )),
            }
        }
        drop(runtime);
        lock_set(&self.vm_watch.replacing).remove(session_id);
    }

    /// Build `session_id` a fresh runtime in place of `dead`, whose VM died,
    /// and return the events that tell a client. The session's MCP servers
    /// keep running, and its lock is not taken: the turn that holds it goes
    /// on, on the fresh VM.
    async fn rebuild_dead_runtime(
        &self,
        session_id: &str,
        dead: &SessionRuntime,
    ) -> Result<Vec<ServerEvent>> {
        let cwd = match &dead.working_dir {
            Some(cwd) => Some(cwd.clone()),
            None => match self.get_session(session_id).await {
                Some(session) => session.lock().await.working_dir.clone(),
                None => None,
            },
        };
        let rebuilt = self
            .rebuild_runtime(session_id, cwd.as_deref(), false)
            .await?;
        let mut events = rebuilt.events(session_id, self.list_commands(session_id).await?);
        events.extend(rebuilt.notices());
        Ok(events)
    }
}

fn lock_set(set: &std::sync::Mutex<HashSet<String>>) -> std::sync::MutexGuard<'_, HashSet<String>> {
    set.lock().unwrap_or_else(|e| e.into_inner())
}
