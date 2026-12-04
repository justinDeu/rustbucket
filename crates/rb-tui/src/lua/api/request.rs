//! `rb.ui.request` (`lua-api.md` 19.14): ask the daemon half of a plugin.
//!
//! The call queues a `ClientRequest::PluginRequest` and returns its id. The
//! runtime sends the queue before its next frame and calls `opts.on_reply`
//! when `PluginReply` comes back, or with an error when the request timed out
//! or could not be sent. The UI's VM runs on the loop thread and a function it
//! is handed may not wait, so the reply is a callback, not a return value.

use super::super::*;
use rb_ipc::ClientRequest;
use rb_lua::doc::{FnDoc, Phase, VmKind, bind};
use std::time::Duration;

/// How long a request may take when the call names no limit.
const DEFAULT_TIMEOUT_MS: u64 = 10_000;

/// The longest limit a call may name. The daemon caps a handler at the same.
const MAX_TIMEOUT_MS: u64 = 300_000;

/// How many requests may wait for a reply at once. A handler that asks in a
/// loop, or a render that asks at every frame, fails here instead of filling
/// the daemon's queue.
pub const MAX_WAITING: usize = 64;

/// How long past its own limit the UI waits for the daemon's answer, which
/// is the more telling one when the handler is what ran out of time.
const GRACE: Duration = Duration::from_secs(2);

/// A request the runtime has yet to send.
#[derive(Debug, PartialEq)]
pub struct Outgoing {
    pub id: u64,
    /// For the session on screen. Otherwise for the daemon's own VM.
    pub session: bool,
    pub plugin: String,
    pub method: String,
    pub params: serde_json::Value,
    pub timeout_ms: u64,
}

impl Outgoing {
    /// The request as it goes on the wire, for `session_id` when it asked
    /// for a session.
    pub fn into_request(self, session_id: Option<&str>) -> ClientRequest {
        ClientRequest::PluginRequest {
            session_id: session_id.filter(|_| self.session).map(str::to_string),
            plugin: self.plugin,
            method: self.method,
            params: self.params,
            id: self.id,
            timeout_ms: Some(self.timeout_ms),
        }
    }
}

struct Waiting {
    plugin: String,
    method: String,
    /// When the UI stops waiting.
    deadline: Instant,
    /// The `on_reply` function, in the callback table.
    callback: Option<String>,
}

/// The requests a plugin's UI half made and the replies still due.
#[derive(Default)]
pub struct PluginRequests {
    next: u64,
    outbox: Vec<Outgoing>,
    waiting: BTreeMap<u64, Waiting>,
}

/// The call's options, checked.
struct Options {
    session: bool,
    timeout_ms: u64,
    on_reply: Option<mlua::Function>,
}

fn options(opts: Option<Table>) -> mlua::Result<Options> {
    let who = "rb.ui.request";
    let mut out = Options {
        session: true,
        timeout_ms: DEFAULT_TIMEOUT_MS,
        on_reply: None,
    };
    let Some(opts) = opts else {
        return Ok(out);
    };
    for pair in opts.pairs::<Value, Value>() {
        let (key, value) = pair?;
        let key = match key {
            Value::String(key) => key.to_str()?.to_string(),
            _ => {
                return Err(mlua::Error::RuntimeError(format!(
                    "{who}: the options table has a key that is not a name"
                )));
            }
        };
        let wrong =
            |what: &str| mlua::Error::RuntimeError(format!("{who}: option {key} must be {what}"));
        match (key.as_str(), value) {
            ("session", Value::Boolean(session)) => out.session = session,
            ("session", _) => return Err(wrong("a boolean")),
            ("timeout_ms", Value::Integer(ms)) if (1..=MAX_TIMEOUT_MS as i64).contains(&ms) => {
                out.timeout_ms = ms as u64;
            }
            ("timeout_ms", _) => {
                return Err(wrong(&format!("an integer from 1 to {MAX_TIMEOUT_MS}")));
            }
            ("on_reply", Value::Function(function)) => out.on_reply = Some(function),
            ("on_reply", _) => return Err(wrong("a function")),
            (other, _) => {
                return Err(mlua::Error::RuntimeError(format!(
                    "{who}: unknown option {other:?} (expected session, timeout_ms or on_reply)"
                )));
            }
        }
    }
    Ok(out)
}

pub(in crate::lua) fn register(
    lua: &Lua,
    ui: &Table,
    registries: &UiRegistries,
) -> mlua::Result<()> {
    let regs = registries.clone();
    bind(
        lua,
        ui,
        FnDoc::sig(
            "rb.ui.request",
            "fun(plugin: string, method: string, params: json, opts?: { session: boolean, timeout_ms: integer, on_reply: fun(reply: json, err: string?) }): integer",
            "Ask the plugin's daemon half, which answers with the handler it registered by `rb.rpc.register`. \
             The request goes to the session on screen, or with `session = false` to the daemon's own VM. \
             `on_reply(reply, err)` runs when the answer comes: `err` is a message when the handler failed, \
             the request timed out (`timeout_ms`, default 10000) or the daemon could not be reached. The call \
             returns the request's id and does not wait. Needs no grant.",
        )
        .phase(Phase::Run)
        .vms(&[VmKind::Ui]),
        move |lua, (plugin, method, params, opts): (String, String, Value, Option<Table>)| {
            let who = "rb.ui.request";
            if plugin.is_empty() || method.is_empty() {
                return Err(mlua::Error::RuntimeError(format!(
                    "{who}: the plugin and the method must be named"
                )));
            }
            let params = lua_value_to_json_serde(params)
                .map_err(|e| mlua::Error::RuntimeError(format!("{who}: params: {e}")))?;
            let options = options(opts)?;
            let mut requests = regs.requests.lock().map_err(lock_err)?;
            if requests.waiting.len() >= MAX_WAITING {
                return Err(mlua::Error::RuntimeError(format!(
                    "{who}: {MAX_WAITING} requests are waiting for a reply already"
                )));
            }
            requests.next += 1;
            let id = requests.next;
            let callback = match options.on_reply {
                Some(function) => {
                    let key = format!("request.{id}");
                    regs.callbacks
                        .lock()
                        .map_err(lock_err)?
                        .register(lua, key.clone(), function)?;
                    Some(key)
                }
                None => None,
            };
            requests.waiting.insert(
                id,
                Waiting {
                    plugin: plugin.clone(),
                    method: method.clone(),
                    deadline: Instant::now() + Duration::from_millis(options.timeout_ms) + GRACE,
                    callback,
                },
            );
            requests.outbox.push(Outgoing {
                id,
                session: options.session,
                plugin,
                method,
                params,
                timeout_ms: options.timeout_ms,
            });
            Ok(id)
        },
    )
}

/// What `on_reply` is given.
pub enum Answer {
    Reply(serde_json::Value),
    Error(String),
}

impl UiLuaHost {
    /// Number this host's requests after those of `old`, the host it
    /// replaces. A reply for a request of the old VM may still be on its way,
    /// and must not match a request of this one.
    pub fn number_requests_after(&self, old: &UiLuaHost) {
        let next = old
            .registries
            .requests
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .next;
        self.registries
            .requests
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .next = next;
    }

    /// The requests made since the last call, oldest first, for the runtime
    /// to send.
    pub fn take_plugin_requests(&self) -> Vec<Outgoing> {
        let mut requests = self
            .registries
            .requests
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut requests.outbox)
    }

    /// When the UI gives up on the earliest request still waiting.
    pub fn plugin_request_deadline(&self) -> Option<Instant> {
        self.registries
            .requests
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .waiting
            .values()
            .map(|waiting| waiting.deadline)
            .min()
    }

    /// Hand `answer` to request `id`'s `on_reply`. False when nothing waits
    /// for `id`: it was answered, timed out, or belongs to a UI that was
    /// rebuilt since.
    pub fn answer_plugin_request(&self, id: u64, answer: Answer) -> Result<bool> {
        let waiting = self
            .registries
            .requests
            .lock()
            .map_err(|_| anyhow!("the request table is poisoned"))?
            .waiting
            .remove(&id);
        let Some(waiting) = waiting else {
            return Ok(false);
        };
        let Some(callback) = waiting.callback else {
            return Ok(true);
        };
        let function = {
            let mut callbacks = self
                .registries
                .callbacks
                .lock()
                .map_err(|_| anyhow!("the callback table is poisoned"))?;
            let function = callbacks.function(&self.lua, &callback).map_err(lua_err)?;
            callbacks.remove(&callback);
            function
        };
        let Some(function) = function else {
            return Ok(true);
        };
        let (reply, error) = match answer {
            Answer::Reply(reply) => (reply, None),
            Answer::Error(message) => (serde_json::Value::Null, Some(message)),
        };
        let deadline = Instant::now() + Duration::from_millis(self.budget.command_callback_ms);
        let reply = json_to_lua_value(&self.lua, &reply).map_err(lua_err)?;
        with_deadline(&self.lua, deadline, || function.call::<()>((reply, error)))
            .map_err(|e| anyhow!("{}.{} reply handler: {e}", waiting.plugin, waiting.method))?;
        Ok(true)
    }

    /// Fail the requests whose time ran out, each with its own message.
    /// Returns the errors the handlers raised.
    pub fn expire_plugin_requests(&self, now: Instant) -> Vec<anyhow::Error> {
        let due: Vec<(u64, String)> = self
            .registries
            .requests
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .waiting
            .iter()
            .filter(|(_, waiting)| waiting.deadline <= now)
            .map(|(id, waiting)| {
                (
                    *id,
                    format!(
                        "[{}] request {}: the daemon did not answer in time",
                        waiting.plugin, waiting.method
                    ),
                )
            })
            .collect();
        due.into_iter()
            .filter_map(|(id, message)| {
                self.answer_plugin_request(id, Answer::Error(message)).err()
            })
            .collect()
    }
}
