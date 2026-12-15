//! The plugin channel (plugins 7.4 and A14): what a plugin's daemon half
//! sends its UI half, and what the UI half asks of the daemon half.
//!
//! The engine moves payloads and requests and never reads them. `rb.emit`
//! reaches [`Engine::emit_plugin_payload`], which keeps the latest payload
//! per (session, plugin, name) and pushes it to the session's clients. A client
//! that opens or attaches gets the kept set from
//! [`Engine::plugin_payload_events`]. A `PluginRequest` reaches
//! [`Engine::plugin_request`], which runs the handler the plugin registered
//! with `rb.rpc.register` in the session's VM.

use crate::Engine;
use crate::bus::SessionBus;
use rb_ipc::ServerEvent;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

/// Told of each payload kept: the session, the plugin, the name and the
/// payload.
pub type PluginTap = Arc<dyn Fn(&str, &str, &str, &Value) + Send + Sync>;

/// How long a request's handler may run when the client names no limit.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// The longest a handler may be given, whatever the client asks.
const REQUEST_TIMEOUT_MAX: Duration = Duration::from_secs(300);

/// The events of payloads that were kept while the map of session buses was
/// being changed, so their bus was not at hand. They wait here, in the order
/// they were kept, and go out before anything later does: a send that finds
/// its bus first sends them, and so does the task spawned for them.
#[derive(Default)]
pub(crate) struct Unsent {
    held: std::sync::Mutex<HashMap<String, Vec<ServerEvent>>>,
}

impl Unsent {
    fn held(&self) -> std::sync::MutexGuard<'_, HashMap<String, Vec<ServerEvent>>> {
        self.held.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn hold(&self, session: &str, event: ServerEvent) {
        self.held()
            .entry(session.to_string())
            .or_default()
            .push(event);
    }

    /// Send what waits for `session`, then `event`, while holding the queue,
    /// so no other send gets between them.
    fn send(&self, bus: &SessionBus, session: &str, event: ServerEvent) {
        let mut held = self.held();
        for waiting in held.remove(session).into_iter().flatten() {
            bus.send(waiting);
        }
        bus.send(event);
    }

    fn flush(&self, bus: &SessionBus, session: &str) {
        let mut held = self.held();
        for waiting in held.remove(session).into_iter().flatten() {
            bus.send(waiting);
        }
    }

    fn forget(&self, session: &str) {
        self.held().remove(session);
    }
}

impl Engine {
    /// Keep `payload` as the latest of (`session`, `plugin`, `name`) and
    /// send it to the session's clients. The error says which cap it broke.
    /// A session that is not open takes nothing. Called from a VM's thread,
    /// so it never waits for a lock the daemon's tasks may hold.
    pub(crate) fn emit_plugin_payload(
        &self,
        session: &str,
        plugin: &str,
        name: &str,
        payload: Value,
    ) -> Result<(), String> {
        let event = ServerEvent::Plugin {
            session_id: Some(session.to_string()),
            plugin: plugin.to_string(),
            name: name.to_string(),
            payload: payload.clone(),
        };
        let tap = self
            .plugin_tap
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let tapped = tap.as_ref().map(|_| payload.clone());
        let registry = self.sessions.clone();
        let bus = match registry.try_buses() {
            Some(buses) => match buses.get(session) {
                Some(bus) => Some(bus.clone()),
                // A handler that runs as the session closes. No client is
                // left to send to, and nothing is kept for a session that is
                // gone.
                None => {
                    tracing::debug!(
                        session_id = session,
                        plugin,
                        name,
                        "payload for a closed session dropped"
                    );
                    return Ok(());
                }
            },
            // The map is being changed this instant. The send goes through
            // the lock the ordinary way.
            None => None,
        };
        let unsent = self.plugin_unsent.clone();
        self.plugin_payloads
            .set(session, plugin, name, payload, || {
                if let (Some(tap), Some(tapped)) = (&tap, &tapped) {
                    tap(session, plugin, name, tapped);
                }
                match bus {
                    Some(bus) => unsent.send(&bus, session, event),
                    None => {
                        unsent.hold(session, event);
                        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
                            return;
                        };
                        let session = session.to_string();
                        runtime.spawn(async move {
                            let bus = registry.bus(&session).await;
                            match bus {
                                Some(bus) => unsent.flush(&bus, &session),
                                None => unsent.forget(&session),
                            }
                        });
                    }
                }
            })
            .map_err(|refused| refused.to_string())
    }

    /// Queue the reply that resets the client's plugin state, then replay
    /// everything kept through that point. A passive session.start hook can
    /// publish between attaching the writer and queuing SessionOpened. Its
    /// first push precedes the reset, so the attach-time mark alone loses it.
    pub fn reply_with_plugin_payloads(
        &self,
        session: &str,
        mut handle: crate::bus::AttachHandle,
        reply: impl FnOnce(),
        send: impl FnMut(ServerEvent),
    ) {
        let ((), mark) = self.plugin_payloads.attach(session, reply);
        handle.payload_mark = mark;
        self.send_plugin_payloads(session, &handle, send);
    }

    /// Hand `send` the payloads `session` held when the client of `handle`
    /// went on its stream, as the events a client that opens or attaches is
    /// sent after the reply that says so. A payload kept since reached the
    /// client on the stream, so it is not sent again, and an older one is not
    /// sent after it. A payload sent while this runs waits for it, so none
    /// is lost and none arrives before an older one.
    pub fn send_plugin_payloads(
        &self,
        session: &str,
        handle: &crate::bus::AttachHandle,
        mut send: impl FnMut(ServerEvent),
    ) {
        self.plugin_payloads
            .each_up_to(session, handle.payload_mark, |payload| {
                send(ServerEvent::Plugin {
                    session_id: Some(session.to_string()),
                    plugin: payload.plugin,
                    name: payload.name,
                    payload: payload.value,
                });
            });
    }

    /// The payloads `session` holds, as events.
    pub fn plugin_payload_events(&self, session: &str) -> Vec<ServerEvent> {
        self.plugin_payloads
            .snapshot(session)
            .into_iter()
            .map(|payload| ServerEvent::Plugin {
                session_id: Some(session.to_string()),
                plugin: payload.plugin,
                name: payload.name,
                payload: payload.value,
            })
            .collect()
    }

    /// Have `tap` told of every payload the engine keeps from now on. For
    /// the test harness, which reads what a plugin emitted.
    #[doc(hidden)]
    pub fn tap_plugin_payloads(&self, tap: PluginTap) {
        *self.plugin_tap.write().unwrap_or_else(|e| e.into_inner()) = Some(tap);
    }

    /// Let go of what `session` held: it is gone.
    pub(crate) fn forget_plugin_payloads(&self, session: &str) {
        self.plugin_payloads.forget(session);
        self.plugin_unsent.forget(session);
    }

    /// Answer a `PluginRequest`: run the handler `plugin` registered for
    /// `method` in `session`'s VM, as a callback of that session, and return
    /// what it returned. `client` is the name the requesting client gave in
    /// `Hello`. A request with no session would go to the daemon's own VM,
    /// which does not exist yet.
    pub async fn plugin_request(
        &self,
        session: Option<&str>,
        client: &str,
        plugin: &str,
        method: &str,
        params: Value,
        timeout: Option<Duration>,
    ) -> Result<Value, String> {
        let _operation = self.admit_operation().map_err(|e| e.to_string())?;
        let Some(session) = session else {
            return Err(
                "the daemon runs no Lua of its own yet, so a plugin request needs a session"
                    .to_string(),
            );
        };
        let runtime = self
            .get_runtime(session)
            .await
            .ok_or_else(|| format!("no live session: {session}"))?;
        let timeout = timeout.unwrap_or(REQUEST_TIMEOUT).min(REQUEST_TIMEOUT_MAX);
        runtime
            .host
            .rpc(crate::script::RpcRequest {
                session: session.to_string(),
                client: client.to_string(),
                plugin: plugin.to_string(),
                method: method.to_string(),
                params,
                timeout,
            })
            .await
    }
}
