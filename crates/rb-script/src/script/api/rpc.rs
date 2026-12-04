//! `rb.rpc.register` (`lua-api.md` 16): the handlers a plugin's UI half
//! calls with `rb.ui.request`.
//!
//! A handler is a Lua function in the VM's callback table under
//! `rpc.<plugin>.<method>`. A request runs it as a callback of the request's
//! session, started by the user, so it may wait and, like a command, may
//! rewind. A second registration of the same method by the same plugin
//! replaces the first, which is how an `after/` script patches a handler.

use super::{channel_name, child_table, fail};
use crate::script::actor::ActorLink;
use futures_util::future::BoxFuture;
use mlua::{Function, Lua};
use rb_lua::actor::{CallError, Callback};
use rb_lua::attribution::{Owner, Root};
use rb_lua::doc::{FnDoc, Phase, VmKind};
use rb_lua::{CallbackTable, json};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const WHAT: &str = "rb.rpc.register";

/// The longest method name.
const METHOD_MAX: usize = 128;

/// One call of a handler.
pub struct RpcRequest {
    /// The session whose callback the handler runs as.
    pub session: String,
    /// What the client said it was in `Hello`.
    pub client: String,
    pub plugin: String,
    pub method: String,
    pub params: Value,
    /// How long the handler may take before it is cancelled.
    pub timeout: Duration,
}

struct Handler {
    callback: String,
    owner: Owner,
}

/// The handlers a VM registered.
pub struct RpcApi {
    handlers: Mutex<HashMap<(String, String), Handler>>,
    callbacks: Arc<Mutex<CallbackTable>>,
    /// The VM's actor, which runs every handler.
    actor: ActorLink,
    /// The CPU budget of one resume, shared with the hooks.
    budget_ms: Arc<AtomicU64>,
}

impl RpcApi {
    pub fn new(actor: ActorLink, budget_ms: Arc<AtomicU64>) -> Arc<Self> {
        Arc::new(Self {
            handlers: Mutex::new(HashMap::new()),
            callbacks: Arc::new(Mutex::new(CallbackTable::new())),
            actor,
            budget_ms,
        })
    }

    fn register(
        &self,
        lua: &Lua,
        plugin: &str,
        method: &str,
        function: Function,
        owner: Owner,
    ) -> mlua::Result<()> {
        let callback = format!("rpc.{plugin}.{method}");
        self.callbacks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .register(lua, callback.clone(), function)?;
        self.handlers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                (plugin.to_string(), method.to_string()),
                Handler { callback, owner },
            );
        Ok(())
    }

    /// The methods `plugin` registered, sorted.
    pub fn methods(&self, plugin: &str) -> Vec<String> {
        let mut methods: Vec<String> = self
            .handlers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .keys()
            .filter(|(owner, _)| owner == plugin)
            .map(|(_, method)| method.clone())
            .collect();
        methods.sort();
        methods
    }

    /// Run the handler `request` names and wait for what it returns. The
    /// handler is queued before this returns, so calls start in the order
    /// they were made. Dropping the future cancels it.
    pub fn call(&self, request: RpcRequest) -> BoxFuture<'static, Result<Value, String>> {
        let RpcRequest {
            session,
            client,
            plugin,
            method,
            params,
            timeout,
        } = request;
        let (callback, owner) = {
            let handlers = self.handlers.lock().unwrap_or_else(|e| e.into_inner());
            match handlers.get(&(plugin.clone(), method.clone())) {
                Some(handler) => (handler.callback.clone(), handler.owner.clone()),
                None => {
                    let known = handlers.keys().any(|(owner, _)| *owner == plugin);
                    let reason = if known {
                        format!("{plugin} has no rpc method {method:?}")
                    } else {
                        format!("no plugin named {plugin:?} registered an rpc method")
                    };
                    return Box::pin(async move { Err(reason) });
                }
            }
        };
        let label = format!("rpc {plugin}.{method}");
        let budget = Duration::from_millis(self.budget_ms.load(Ordering::Relaxed)).min(timeout);
        let spec = Callback {
            label: label.clone(),
            root: Root::new(owner, label.clone()),
            session: Some(session.clone()),
            // The user asked for it from their client, as for a command.
            user_started: true,
            budget,
            exceeded: "rpc budget exceeded",
        };
        // Off the turn path: a request is no part of a turn, and Ctrl-C does
        // not end it. The session's end does.
        let token = self.actor.scopes().callback_token(Some(&session), false);
        let callbacks = self.callbacks.clone();
        let answer = self.actor.call(
            spec,
            token,
            timeout,
            move |lua| {
                let function = callbacks
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .function(lua, &callback)?
                    .ok_or_else(|| {
                        mlua::Error::RuntimeError("the handler was removed".to_string())
                    })?;
                let ctx = lua.create_table()?;
                ctx.set("session_id", session)?;
                ctx.set("client", client)?;
                Ok((
                    function,
                    mlua::MultiValue::from_vec(vec![
                        json::to_lua(lua, &params)?,
                        mlua::Value::Table(ctx),
                    ]),
                ))
            },
            |_, values| {
                json::from_lua(&rb_lua::actor::first(values)).map_err(|e| {
                    mlua::Error::RuntimeError(format!("the return value is not data: {e}"))
                })
            },
        );
        Box::pin(async move {
            answer.await.map_err(|error| {
                let reason = match error {
                    CallError::Failed(message) => message,
                    other => other.to_string(),
                };
                format!("[{plugin}] rpc:{method}: {reason}")
            })
        })
    }
}

pub fn install(lua: &Lua, api: Arc<RpcApi>) -> mlua::Result<()> {
    let namespace = child_table(&rb_lua::rb_table(lua)?, lua, "rpc")?;
    namespace.set(
        "register",
        lua.create_function(move |lua, (method, function): (String, Function)| {
            let attribution = rb_lua::attribution::check_registration(lua, WHAT)?;
            let plugin = channel_name(&attribution.owner).ok_or_else(|| {
                fail(
                    WHAT,
                    "only a plugin, the user's files and the project's files register methods",
                )
            })?;
            if method.is_empty() || method.len() > METHOD_MAX {
                return Err(fail(
                    WHAT,
                    format!(
                        "the method name must be 1 to {METHOD_MAX} bytes, not {}",
                        method.len()
                    ),
                ));
            }
            api.register(lua, &plugin, &method, function, attribution.owner)
        })?,
    )?;
    rb_lua::doc::register(
        lua,
        FnDoc::sig(
            "rb.rpc.register",
            "fun(method: string, fn: fun(params: json, ctx: { session_id: string?, client: string }): json)",
            "Answer `rb.ui.request(<this plugin>, method, params)` from the plugin's UI half. The handler \
             runs as a callback of the request's session, may wait, and returns data for the UI. An error \
             it raises reaches the caller as the request's error. The same method registered again \
             replaces the handler.",
        )
        .phase(Phase::Reg)
        .vms(&[VmKind::Session]),
    )
}
