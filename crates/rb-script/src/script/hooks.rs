//! The Lua side of hooks: `rb.on`, `rb.off`, `rb.hooks.list` and
//! `rb.hooks.register_command`.
//!
//! A handler is a Lua function in the VM's [`CallbackTable`], under the
//! handler's id, and a [`DataHook`] that knows its event, filter and options
//! and calls the function through [`LuaBackend`]. The table is Rust data, so a
//! script cannot drop another script's handlers. [`HookTable`] holds
//! the hooks in registration order. `LuaHost` runs them as one more producer
//! of its session's hook bus, so Lua handlers merge with Rust hooks and
//! command hooks by the same rules.

use crate::hooks::{
    CommandHookSpec, DEFAULT_PRIORITY, DataHook, HookBackend, HookCtx, HookMatch, HookMeta,
    MAX_LUA_TIMEOUT, PASSIVE_TIMEOUT, PassiveQueue, SharedCtx,
};
use crate::script::actor::ActorLink;
use anyhow::{Result, anyhow};
use async_trait::async_trait;
use futures_util::future::BoxFuture;
use mlua::{Lua, Table, Value};
use rb_agent::hooks::{HookBus, Hooks};
use rb_lua::actor::{CallError, Callback};
use rb_lua::attribution::{Owner, Root};
use rb_lua::doc::VmKind;
use rb_lua::{CallbackTable, json};
use rb_schema::hook::{DaemonEvent, HookEvent};
use rb_tools::exec::Exec;
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Runs a registered Lua function as a callback on the VM's actor.
struct LuaBackend {
    /// The VM's actor. It holds no handle on the VM: the VM owns the `rb.on`
    /// closures that own the hook table that owns this backend.
    actor: ActorLink,
    /// The CPU budget of one resume, shared with the host so tests can
    /// shorten it. A handler's own `timeout_ms` can only lower it.
    budget_ms: Arc<AtomicU64>,
    callbacks: Arc<Mutex<CallbackTable>>,
    id: String,
    /// Who registered the handler: the root its callbacks run under.
    owner: String,
}

#[async_trait]
impl HookBackend for LuaBackend {
    async fn invoke(
        &self,
        event: HookEvent,
        ctx: HookCtx,
        timeout: Duration,
    ) -> Result<serde_json::Value, String> {
        self.begin(event, ctx, timeout).await
    }

    fn start(
        self: Arc<Self>,
        event: HookEvent,
        ctx: HookCtx,
        timeout: Duration,
    ) -> BoxFuture<'static, Result<serde_json::Value, String>> {
        Box::pin(self.begin(event, ctx, timeout))
    }
}

impl LuaBackend {
    /// Queue the handler on the actor now and return the wait for its answer.
    /// It runs as the session that fired the event. A handler of an active
    /// event is in that session's turn, a passive one in the session.
    fn begin(
        &self,
        event: HookEvent,
        ctx: HookCtx,
        timeout: Duration,
    ) -> impl Future<Output = Result<serde_json::Value, String>> + Send + 'static + use<> {
        let session = ctx.session_id().map(str::to_string);
        self.begin_as(event.name(), event.is_active(), session, ctx, timeout)
    }

    /// [`begin`](Self::begin) for the event `name`, run as `session` (none
    /// for a daemon event, whose handler serves no session).
    fn begin_as(
        &self,
        name: &str,
        active: bool,
        session: Option<String>,
        ctx: HookCtx,
        timeout: Duration,
    ) -> impl Future<Output = Result<serde_json::Value, String>> + Send + 'static + use<> {
        let budget = Duration::from_millis(self.budget_ms.load(Ordering::Relaxed)).min(timeout);
        let spec = Callback {
            label: format!("hook {} ({name})", self.id),
            root: Root::new(Owner::from_key(&self.owner), format!("hook {}", self.id)),
            session: session.clone(),
            // A hook is an event's handler, never the user's own command.
            user_started: false,
            budget,
            exceeded: "hook budget exceeded",
        };
        let token = self
            .actor
            .scopes()
            .callback_token(session.as_deref(), active);
        let callbacks = self.callbacks.clone();
        let id = self.id.clone();
        let answer = self.actor.call(
            spec,
            token,
            timeout,
            move |lua| {
                let function = callbacks
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .function(lua, &id)?;
                let function = match function {
                    Some(function) => function,
                    // Removed after the event fired: it answers nothing.
                    None => lua.create_function(|_, ()| Ok(()))?,
                };
                // Straight from the Rust value to the table, on the VM's
                // thread.
                let ctx = ctx.to_lua(lua)?;
                Ok((function, mlua::MultiValue::from_vec(vec![ctx])))
            },
            |_, values| {
                json::from_lua(&rb_lua::actor::first(values)).map_err(|e| {
                    mlua::Error::RuntimeError(format!("the return value is not data: {e}"))
                })
            },
        );
        async move {
            match answer.await {
                Ok(value) => Ok(value),
                // The session's VM is gone: nothing left to run.
                Err(CallError::Gone) => Ok(serde_json::Value::Null),
                Err(error) => Err(error.to_string()),
            }
        }
    }
}

/// One registered Lua handler.
struct Entry {
    hook: Arc<DataHook>,
    seq: u64,
}

/// The handlers a VM has registered, in registration order.
#[derive(Default)]
pub struct HookTable {
    entries: Vec<Entry>,
    next_seq: u64,
    plugin_authorities: std::collections::BTreeMap<String, crate::hooks::HookAuthority>,
}

impl HookTable {
    /// Apply the same resolved grants to handlers registered in Lua as
    /// to command hooks declared in hooks.json.
    pub(super) fn set_plugin_grants(&mut self, set: &crate::plugins::ResolvedSet) {
        self.plugin_authorities = set
            .loaded()
            .map(|plugin| {
                (
                    format!("plugin:{}", plugin.name()),
                    crate::hooks::HookAuthority::from_grants(&plugin.info.grants),
                )
            })
            .collect();
    }

    fn apply_grants(&self, meta: &mut HookMeta) {
        if let Some(authority) = self.plugin_authorities.get(&meta.owner) {
            meta.authority = authority.clone();
        }
    }

    /// The handlers as hooks, in the order they run: lower priority first,
    /// then in registration order.
    pub fn hooks(&self) -> Vec<Arc<dyn Hooks>> {
        let mut ordered: Vec<&Entry> = self.entries.iter().collect();
        ordered.sort_by_key(|entry| (entry.hook.meta().priority, entry.seq));
        ordered
            .into_iter()
            .map(|entry| entry.hook.clone() as Arc<dyn Hooks>)
            .collect()
    }

    /// The handlers in the order they run, as the data hooks they are.
    pub fn data_hooks(&self) -> Vec<Arc<DataHook>> {
        let mut ordered: Vec<&Entry> = self.entries.iter().collect();
        ordered.sort_by_key(|entry| (entry.hook.meta().priority, entry.seq));
        ordered
            .into_iter()
            .map(|entry| entry.hook.clone())
            .collect()
    }

    /// The handlers as one bus.
    pub fn bus(&self) -> HookBus {
        HookBus::new(self.hooks())
    }

    /// The handlers as a bus for one event: they share one copy of its
    /// context. Built per event, because the copy is of the event in flight.
    pub fn bus_for_one_event(&self) -> HookBus {
        let shared = SharedCtx::new();
        HookBus::new(
            self.data_hooks()
                .into_iter()
                .map(|hook| Arc::new(hook.sharing(&shared)) as Arc<dyn Hooks>)
                .collect(),
        )
    }

    /// Whether any handler listens for `event`.
    pub fn wants(&self, event: HookEvent) -> bool {
        self.entries
            .iter()
            .any(|entry| entry.hook.meta().event == event)
    }

    fn metas(&self, event: Option<HookEvent>) -> Vec<&HookMeta> {
        let mut ordered: Vec<&Entry> = self
            .entries
            .iter()
            .filter(|entry| event.is_none_or(|event| entry.hook.meta().event == event))
            .collect();
        ordered.sort_by_key(|entry| (entry.hook.meta().priority, entry.seq));
        ordered.into_iter().map(|entry| entry.hook.meta()).collect()
    }
}

/// One handler of a daemon event.
struct DaemonEntry {
    id: String,
    event: DaemonEvent,
    owner: String,
    priority: i32,
    timeout: Duration,
    seq: u64,
    backend: Arc<LuaBackend>,
}

/// The handlers the daemon VM has registered for daemon events.
#[derive(Default)]
pub struct DaemonTable {
    entries: Vec<DaemonEntry>,
    next_seq: u64,
}

impl DaemonTable {
    fn ordered(&self, event: Option<DaemonEvent>) -> Vec<&DaemonEntry> {
        let mut ordered: Vec<&DaemonEntry> = self
            .entries
            .iter()
            .filter(|entry| event.is_none_or(|event| entry.event == event))
            .collect();
        ordered.sort_by_key(|entry| (entry.priority, entry.seq));
        ordered
    }
}

/// Run the handlers of the daemon event `event` with `ctx`, one at a time in
/// the order the events fired, off the caller's path. Each handler starts on
/// the VM's actor before this returns, so a later event cannot overtake it.
/// Must be called inside a tokio runtime.
pub fn fire_daemon(api: &HooksApi, event: DaemonEvent, ctx: &serde_json::Value) {
    let handlers: Vec<(String, Arc<LuaBackend>, Duration)> = api
        .daemon
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .ordered(Some(event))
        .into_iter()
        .map(|entry| (entry.id.clone(), entry.backend.clone(), entry.timeout))
        .collect();
    if handlers.is_empty() {
        return;
    }
    // One copy of the context for every handler.
    let shared = HookCtx::raw(ctx.clone());
    for (id, backend, timeout) in handlers {
        let run = backend.begin_as(event.name(), false, None, shared.clone(), timeout);
        api.queue.submit(async move {
            if let Err(error) = run.await {
                tracing::warn!(hook = %id, event = event.name(), %error, "hook failed");
            }
        });
    }
}

/// Whether a daemon handler listens for `event`.
pub fn daemon_wants(api: &HooksApi, event: DaemonEvent) -> bool {
    !api.daemon
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .ordered(Some(event))
        .is_empty()
}

/// What `rb.on` needs from the host that owns the VM.
#[derive(Clone)]
pub struct HooksApi {
    pub table: Arc<Mutex<HookTable>>,
    /// The handler functions, under the handlers' ids.
    pub callbacks: Arc<Mutex<CallbackTable>>,
    /// The VM's actor, which runs every handler.
    pub actor: ActorLink,
    pub budget_ms: Arc<AtomicU64>,
    pub queue: Arc<PassiveQueue>,
    /// Who the handlers registered now belong to: `user` while the global
    /// `init.lua` loads, `project` while the project's does.
    pub owner: Arc<Mutex<String>>,
    /// Where the command hooks a script registers start their processes. The
    /// engine sets it before `init.lua` loads (`LuaHost::set_exec`). A host
    /// that never runs a hook, such as the one that only reads providers, keeps
    /// the local default.
    pub exec: Arc<Mutex<Exec>>,
    /// Which VM the handlers belong to. The daemon VM listens for daemon
    /// events, a session VM for session events.
    pub kind: VmKind,
    /// The daemon VM loads a `plugin/` half now: what it registers for the
    /// daemon is dropped.
    pub scratch: Arc<AtomicBool>,
    /// The daemon VM's handlers of daemon events.
    pub daemon: Arc<Mutex<DaemonTable>>,
}

impl HooksApi {
    pub fn new(kind: VmKind, budget: Duration, actor: ActorLink) -> Self {
        Self {
            kind,
            scratch: Arc::new(AtomicBool::new(false)),
            daemon: Arc::new(Mutex::new(DaemonTable::default())),
            table: Arc::new(Mutex::new(HookTable::default())),
            callbacks: Arc::new(Mutex::new(CallbackTable::new())),
            actor,
            budget_ms: Arc::new(AtomicU64::new(
                u64::try_from(budget.as_millis()).unwrap_or(u64::MAX),
            )),
            queue: PassiveQueue::new(),
            owner: Arc::new(Mutex::new("user".to_string())),
            exec: Arc::new(Mutex::new(Exec::local())),
        }
    }
}

/// Register `rb.on`, `rb.off` and `rb.hooks` on the global `rb` table.
///
/// ```lua
/// local h = rb.on("tool.call", function(ctx) ... end, {
///   priority = 50,        -- lower runs first
///   guard = false,        -- true: an error or a timeout denies
///   match = { tool = "shell" },
///   timeout_ms = 5000,
///   id = "my-hook",
/// })
/// h:remove()              -- or rb.off(h)
/// ```
///
/// The events and what each returns are `lua-api.md` section 3.2. Errors in
/// handlers are isolated and logged, never fatal.
pub fn register_rb_hooks(lua: &Lua, api: HooksApi) -> Result<()> {
    register_inner(lua, api).map_err(|e| anyhow!("register_rb_hooks: {e}"))
}

fn register_inner(lua: &Lua, api: HooksApi) -> mlua::Result<()> {
    let rb = rb_lua::rb_table(lua)?;

    let on_api = api.clone();
    let on_fn = lua.create_function(
        move |lua, (event, callback, opts): (String, mlua::Function, Option<Table>)| {
            register_handler(lua, &on_api, &event, callback, opts)
        },
    )?;
    rb.set("on", on_fn)?;

    let off_api = api.clone();
    let off_fn = lua.create_function(move |_, handle: Table| {
        let id: String = handle.get("id")?;
        remove_handler(&off_api, &id);
        Ok(())
    })?;
    rb.set("off", off_fn)?;

    let hooks = lua.create_table()?;
    let list_api = api.clone();
    let list_fn = lua.create_function(move |lua, event: Option<String>| {
        let out = lua.create_table()?;
        let mut count = 0;
        let mut push = |id: &str, event: &str, owner: &str, priority: i32, guard: bool| {
            let row = lua.create_table()?;
            row.set("id", id)?;
            row.set("event", event)?;
            row.set("owner", owner)?;
            row.set("priority", priority)?;
            row.set("guard", guard)?;
            row.set("disabled", false)?;
            count += 1;
            out.set(count, row)
        };
        // A daemon event's handlers live in a table of their own.
        let daemon_filter = match &event {
            Some(name) if list_api.kind == VmKind::Daemon => DaemonEvent::from_name(name),
            _ => None,
        };
        if list_api.kind == VmKind::Daemon && (event.is_none() || daemon_filter.is_some()) {
            let daemon = list_api.daemon.lock().unwrap_or_else(|e| e.into_inner());
            for entry in daemon.ordered(daemon_filter) {
                push(
                    &entry.id,
                    entry.event.name(),
                    &entry.owner,
                    entry.priority,
                    false,
                )?;
            }
        }
        if daemon_filter.is_none() {
            let filter = match event {
                None => None,
                Some(name) => Some(
                    HookEvent::from_name(&name)
                        .ok_or_else(|| unknown_event(list_api.kind, &name))?,
                ),
            };
            let table = list_api.table.lock().unwrap_or_else(|e| e.into_inner());
            for meta in table.metas(filter) {
                push(
                    &meta.id,
                    meta.event.name(),
                    &meta.owner,
                    meta.priority,
                    meta.guard,
                )?;
            }
        }
        Ok(out)
    })?;
    hooks.set("list", list_fn)?;
    let command_api = api;
    let register_command = lua.create_function(move |_, spec: mlua::Value| {
        let json = json::from_lua(&spec)?;
        register_command_hook(&command_api, &json)
    })?;
    hooks.set("register_command", register_command)?;
    rb.set("hooks", hooks)?;
    Ok(())
}

/// `rb.hooks.register_command`: a command hook, a program that gets the
/// event as JSON on stdin (see [`crate::hooks::command`]). It is the
/// registering file's own hook: no more power than a Lua handler of the same
/// owner.
fn register_command_hook(api: &HooksApi, spec: &serde_json::Value) -> mlua::Result<()> {
    let owner = api.owner.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let mut table = api.table.lock().unwrap_or_else(|e| e.into_inner());
    let index = table
        .entries
        .iter()
        .filter(|entry| entry.hook.meta().owner == owner)
        .count();
    let mut spec = CommandHookSpec::parse(spec, index, &owner)
        .map_err(|e| mlua::Error::RuntimeError(format!("rb.hooks.register_command: {e}")))?;
    table.apply_grants(&mut spec.meta);
    if table
        .entries
        .iter()
        .any(|entry| entry.hook.meta().id == spec.meta.id)
    {
        return Err(mlua::Error::RuntimeError(format!(
            "rb.hooks.register_command: a hook with id {:?} is already registered",
            spec.meta.id
        )));
    }
    let exec = api.exec.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let seq = table.next_seq;
    table.next_seq += 1;
    table.entries.push(Entry {
        hook: Arc::new(spec.into_hook(api.queue.clone(), exec)),
        seq,
    });
    Ok(())
}

fn unknown_event(kind: VmKind, name: &str) -> mlua::Error {
    // Every VM takes both kinds: each runs the handlers of its own.
    let _ = kind;
    let mut names: Vec<&str> = DaemonEvent::ALL.iter().map(|event| event.name()).collect();
    names.extend(HookEvent::ALL.iter().map(|event| event.name()));
    mlua::Error::RuntimeError(format!(
        "rb.on: unknown event {name:?}; expected one of {}",
        names.join(", ")
    ))
}

fn register_handler(
    lua: &Lua,
    api: &HooksApi,
    event: &str,
    callback: mlua::Function,
    opts: Option<Table>,
) -> mlua::Result<Table> {
    if api.kind == VmKind::Daemon {
        if let Some(event) = DaemonEvent::from_name(event) {
            return register_daemon_handler(lua, api, event, callback, opts);
        }
        // A session event in the daemon VM has no session to fire it: it is
        // accepted, so one `init.lua` serves every VM, and never runs.
        if HookEvent::from_name(event).is_some() {
            return inert_handle(lua, api, event);
        }
    } else if DaemonEvent::from_name(event).is_some() {
        // A daemon event in another VM: the daemon's VM runs the same file
        // and takes the handler there.
        return inert_handle(lua, api, event);
    }
    let event = HookEvent::from_name(event).ok_or_else(|| unknown_event(api.kind, event))?;
    let owner = api.owner.lock().unwrap_or_else(|e| e.into_inner()).clone();

    let mut table = api.table.lock().unwrap_or_else(|e| e.into_inner());
    let sequence = table
        .entries
        .iter()
        .filter(|entry| entry.hook.meta().event == event && entry.hook.meta().owner == owner)
        .count()
        + 1;
    let mut meta = HookMeta::new(
        format!("{owner}:{}:{sequence}", event.name()),
        event,
        &owner,
    );
    table.apply_grants(&mut meta);
    if let Some(opts) = opts {
        read_options(&opts, &mut meta)?;
    }
    if table
        .entries
        .iter()
        .any(|entry| entry.hook.meta().id == meta.id)
    {
        return Err(mlua::Error::RuntimeError(format!(
            "rb.on: a hook with id {:?} is already registered",
            meta.id
        )));
    }

    let id = meta.id.clone();
    api.callbacks
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .register(lua, id.as_str(), callback)?;

    let backend = Arc::new(LuaBackend {
        actor: api.actor.clone(),
        budget_ms: api.budget_ms.clone(),
        callbacks: api.callbacks.clone(),
        id: id.clone(),
        owner: owner.clone(),
    });
    let seq = table.next_seq;
    table.next_seq += 1;
    table.entries.push(Entry {
        hook: Arc::new(DataHook::new(meta, backend, api.queue.clone())),
        seq,
    });
    drop(table);

    handle_for(lua, api, id)
}

/// A handle for a handler that was dropped on registration.
fn inert_handle(lua: &Lua, api: &HooksApi, event: &str) -> mlua::Result<Table> {
    let owner = api.owner.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let handle = lua.create_table()?;
    handle.set("id", format!("{owner}:{event}:dropped"))?;
    handle.set("remove", lua.create_function(|_, _: Table| Ok(()))?)?;
    Ok(handle)
}

/// `rb.on` for a daemon event in the daemon VM. A `plugin/` half's handler
/// is dropped (it loads in scratch mode, plugins 7.3).
fn register_daemon_handler(
    lua: &Lua,
    api: &HooksApi,
    event: DaemonEvent,
    callback: mlua::Function,
    opts: Option<Table>,
) -> mlua::Result<Table> {
    if api.scratch.load(Ordering::SeqCst) {
        return inert_handle(lua, api, event.name());
    }
    let owner = api.owner.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let mut priority = DEFAULT_PRIORITY;
    let mut timeout = PASSIVE_TIMEOUT;
    let mut custom_id = None;
    if let Some(opts) = opts {
        for pair in opts.pairs::<String, Value>() {
            let (key, value) = pair?;
            match (key.as_str(), value) {
                ("priority", Value::Integer(n)) => {
                    priority = i32::try_from(n).map_err(|_| {
                        mlua::Error::RuntimeError("rb.on: `priority` is out of range".to_string())
                    })?;
                }
                ("timeout_ms", Value::Integer(ms)) if ms > 0 => {
                    timeout = Duration::from_millis(ms.unsigned_abs()).min(MAX_LUA_TIMEOUT);
                }
                ("timeout_ms", _) => {
                    return Err(mlua::Error::RuntimeError(
                        "rb.on: `timeout_ms` must be above zero".to_string(),
                    ));
                }
                ("id", Value::String(id)) if !id.as_bytes().is_empty() => {
                    custom_id = Some(id.to_str()?.to_string());
                }
                ("id", _) => {
                    return Err(mlua::Error::RuntimeError(
                        "rb.on: `id` must not be empty".to_string(),
                    ));
                }
                ("guard" | "match", _) => {
                    return Err(mlua::Error::RuntimeError(format!(
                        "rb.on: `{key}` means nothing for {}: a daemon event is passive and \
                         carries no tool, agent or mode",
                        event.name()
                    )));
                }
                _ => {
                    return Err(mlua::Error::RuntimeError(format!(
                        "rb.on: unknown option {key:?} for {}",
                        event.name()
                    )));
                }
            }
        }
    }
    let mut table = api.daemon.lock().unwrap_or_else(|e| e.into_inner());
    let sequence = table
        .entries
        .iter()
        .filter(|entry| entry.event == event && entry.owner == owner)
        .count()
        + 1;
    let id = custom_id.unwrap_or_else(|| format!("{owner}:{}:{sequence}", event.name()));
    let taken = table.entries.iter().any(|entry| entry.id == id)
        || api
            .table
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .metas(None)
            .iter()
            .any(|meta| meta.id == id);
    if taken {
        return Err(mlua::Error::RuntimeError(format!(
            "rb.on: a hook with id {id:?} is already registered"
        )));
    }
    api.callbacks
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .register(lua, id.as_str(), callback)?;
    let backend = Arc::new(LuaBackend {
        actor: api.actor.clone(),
        budget_ms: api.budget_ms.clone(),
        callbacks: api.callbacks.clone(),
        id: id.clone(),
        owner: owner.clone(),
    });
    let seq = table.next_seq;
    table.next_seq += 1;
    table.entries.push(DaemonEntry {
        id: id.clone(),
        event,
        owner,
        priority,
        timeout,
        seq,
        backend,
    });
    drop(table);
    handle_for(lua, api, id)
}

/// The handle `rb.on` returns: the handler's `id` and a `remove` method.
fn handle_for(lua: &Lua, api: &HooksApi, id: String) -> mlua::Result<Table> {
    let handle = lua.create_table()?;
    handle.set("id", id)?;
    let remove_api = api.clone();
    handle.set(
        "remove",
        lua.create_function(move |_, handle: Table| {
            let id: String = handle.get("id")?;
            remove_handler(&remove_api, &id);
            Ok(())
        })?,
    )?;
    Ok(handle)
}

fn read_options(opts: &Table, meta: &mut HookMeta) -> mlua::Result<()> {
    if let Some(id) = opts.get::<Option<String>>("id")? {
        if id.is_empty() {
            return Err(mlua::Error::RuntimeError(
                "rb.on: `id` must not be empty".to_string(),
            ));
        }
        meta.id = id;
    }
    meta.priority = opts
        .get::<Option<i32>>("priority")?
        .unwrap_or(DEFAULT_PRIORITY);
    meta.guard = opts.get::<Option<bool>>("guard")?.unwrap_or(false);
    if let Some(ms) = opts.get::<Option<u64>>("timeout_ms")? {
        if ms == 0 {
            return Err(mlua::Error::RuntimeError(
                "rb.on: `timeout_ms` must be above zero".to_string(),
            ));
        }
        meta.timeout = Duration::from_millis(ms).min(MAX_LUA_TIMEOUT);
    }
    let filter: Value = opts.get("match")?;
    if !matches!(filter, Value::Nil) {
        let json = json::from_lua(&filter)?;
        meta.matcher = HookMatch::from_value(&json)
            .map_err(|e| mlua::Error::RuntimeError(format!("rb.on: {e}")))?;
    }
    meta.fields = read_fields(opts.get("fields")?)?;
    Ok(())
}

/// `fields`: one name or a list of names, the top-level fields of the
/// context the handler reads. The context then holds those and `event`.
fn read_fields(value: Value) -> mlua::Result<Option<Arc<[String]>>> {
    let refuse = || {
        mlua::Error::RuntimeError(
            "rb.on: `fields` is a field name or a list of field names".to_string(),
        )
    };
    let names: Vec<String> = match value {
        Value::Nil => return Ok(None),
        Value::String(name) => vec![name.to_str()?.to_string()],
        Value::Table(list) => {
            let mut names = Vec::new();
            for pair in list.pairs::<Value, Value>() {
                let (key, name) = pair?;
                match (key, name) {
                    (Value::Integer(_), Value::String(name)) => {
                        names.push(name.to_str()?.to_string())
                    }
                    _ => return Err(refuse()),
                }
            }
            names
        }
        _ => return Err(refuse()),
    };
    if names.iter().any(String::is_empty) {
        return Err(refuse());
    }
    Ok(Some(names.into()))
}

fn remove_handler(api: &HooksApi, id: &str) {
    api.table
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .entries
        .retain(|entry| entry.hook.meta().id != id);
    api.daemon
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .entries
        .retain(|entry| entry.id != id);
    api.callbacks
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(id);
}

#[cfg(test)]
mod tests {
    use super::*;
    use rb_lua::actor::{Actor, ActorOptions};
    use rb_schema::hook::*;
    use serde_json::json;

    /// Generous budget for tests that assert normal (non-timeout) behaviour —
    /// none of these callbacks come close to it.
    const TEST_BUDGET: Duration = Duration::from_secs(5);

    struct Rig {
        actor: Option<Actor>,
        lua: Lua,
        api: HooksApi,
    }

    impl Drop for Rig {
        fn drop(&mut self) {
            drop(self.actor.take());
        }
    }

    impl Rig {
        fn new(budget: Duration) -> Self {
            let lua = Lua::new();
            let actor = Actor::new(&lua, ActorOptions::default()).expect("actor");
            let api = HooksApi::new(
                VmKind::Session,
                budget,
                ActorLink::install(&lua, actor.link()),
            );
            register_rb_hooks(&lua, api.clone()).expect("hooks");
            Self {
                actor: Some(actor),
                lua,
                api,
            }
        }

        fn exec(&self, source: &str) {
            self.lua.load(source).exec().expect("lua exec ok");
        }

        fn bus(&self) -> HookBus {
            self.api.table.lock().unwrap().bus()
        }

        /// The bus the host fires one event on: its handlers share the
        /// context.
        fn one_event_bus(&self) -> HookBus {
            self.api.table.lock().unwrap().bus_for_one_event()
        }

        fn global<T: mlua::FromLua>(&self, name: &str) -> T {
            self.lua.globals().get(name).expect("global")
        }
    }

    fn tool_ctx(tool: &str, input: serde_json::Value) -> ToolRunCtx {
        ToolRunCtx {
            call: ToolCallCtx {
                session_id: "s1".into(),
                turn_id: "t1".into(),
                tool: tool.into(),
                tool_use_id: "call_1".into(),
                input,
                cwd: "/work".into(),
                agent: None,
                mode: "regular".into(),
                category: "execute".into(),
                resources: vec![],
                command: None,
                mcp: None,
            },
            approved: false,
        }
    }

    fn start_ctx() -> SessionStartCtx {
        SessionStartCtx {
            session_id: "s-123".into(),
            cwd: "/tmp/project".into(),
            project_root: None,
            provider: "anthropic".into(),
            model: "claude-4".into(),
            mode: "regular".into(),
            agent: None,
            parent_session_id: None,
            source: SessionSource::Open,
        }
    }

    /// Dropped with the VM it is stored in.
    struct DropMarker(Arc<std::sync::atomic::AtomicBool>);

    impl Drop for DropMarker {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    /// Regression: the handlers' backend held a strong handle to the VM, and
    /// the VM owns the `rb.on` closures that own the table that owns the
    /// backend. One registered handler kept the whole VM alive for the life
    /// of the process.
    #[tokio::test]
    async fn a_registered_handler_does_not_keep_its_vm_alive() {
        let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let rig = Rig::new(TEST_BUDGET);
        rig.lua.set_app_data(DropMarker(dropped.clone()));
        rig.exec(
            r#"
            rb.on("session.start", function(ctx) end)
            rb.on("tool.call", function(ctx) end)
        "#,
        );
        // A passive handler has run, so the queue's drain task exists too.
        let bus = rig.bus();
        bus.session_start(&start_ctx()).await;
        bus.settle().await;

        let mut rig = rig;
        drop(rig.actor.take());
        let api = rig.api.clone();
        drop(rig);

        assert!(dropped.load(Ordering::SeqCst), "the VM was not dropped");
        // The host still holds the table. A handler of a dropped VM does
        // nothing and does not fail the event.
        let bus = api.table.lock().unwrap().bus();
        let verdict = bus
            .tool_call(&tool_ctx("shell", json!({"command": "ls"})))
            .await;
        assert_eq!(verdict, ToolVerdict::Proceed);
    }

    #[tokio::test]
    async fn on_registers_without_firing() {
        let rig = Rig::new(TEST_BUDGET);
        rig.exec(
            r#"
            fired = false
            rb.on("session.start", function(ctx) fired = true end)
        "#,
        );
        assert!(
            !rig.global::<bool>("fired"),
            "hook should not fire on registration"
        );
    }

    #[tokio::test]
    async fn session_start_gets_its_context_and_runs_off_the_turn_path() {
        let rig = Rig::new(TEST_BUDGET);
        rig.exec(
            r#"
            rb.on("session.start", function(ctx)
                captured_id = ctx.session_id
                captured_cwd = ctx.cwd
                captured_provider = ctx.provider
                captured_model = ctx.model
                captured_source = ctx.source
                captured_event = ctx.event
            end)
        "#,
        );
        let bus = rig.bus();
        bus.session_start(&start_ctx()).await;
        bus.settle().await;

        assert_eq!(rig.global::<String>("captured_id"), "s-123");
        assert_eq!(rig.global::<String>("captured_cwd"), "/tmp/project");
        assert_eq!(rig.global::<String>("captured_provider"), "anthropic");
        assert_eq!(rig.global::<String>("captured_model"), "claude-4");
        assert_eq!(rig.global::<String>("captured_source"), "open");
        assert_eq!(rig.global::<String>("captured_event"), "session.start");
    }

    /// The names hooks had before the dotted events are gone (owner
    /// decision, 2026-10-05).
    #[tokio::test]
    async fn the_old_event_names_are_refused() {
        let rig = Rig::new(TEST_BUDGET);
        for old in ["before_tool", "after_tool", "after_turn", "session_start"] {
            let error = rig
                .lua
                .load(format!("rb.on({old:?}, function() end)"))
                .exec()
                .expect_err(old);
            assert!(
                error.to_string().contains("unknown event"),
                "{old}: {error}"
            );
        }
    }

    #[tokio::test]
    async fn tool_call_sees_the_call() {
        let rig = Rig::new(TEST_BUDGET);
        rig.exec(
            r#"
            rb.on("tool.call", function(ctx)
                seen = ctx.tool .. "|" .. ctx.tool_use_id .. "|" .. ctx.input.command
                    .. "|" .. ctx.cwd .. "|" .. ctx.session_id .. "|" .. ctx.event
            end)
        "#,
        );
        let verdict = rig
            .bus()
            .tool_call(&tool_ctx("shell", json!({"command": "ls"})))
            .await;
        assert_eq!(verdict, ToolVerdict::Proceed);
        assert_eq!(
            rig.global::<String>("seen"),
            "shell|call_1|ls|/work|s1|tool.call"
        );
    }

    fn result_ctx(tool: &str, output: &str) -> ToolResultCtx {
        ToolResultCtx {
            call: tool_ctx(tool, json!({"path": "a.rs"})).call,
            output: output.into(),
            is_error: false,
            duration_ms: 1,
            truncated: false,
            modified_by: vec![],
        }
    }

    #[tokio::test]
    async fn a_handler_that_names_its_fields_gets_only_those() {
        let rig = Rig::new(TEST_BUDGET);
        rig.exec(
            r#"
            calls = 0
            rb.on("tool.result", function(ctx)
                calls = calls + 1
                local keys = {}
                for k in pairs(ctx) do keys[#keys + 1] = k end
                table.sort(keys)
                seen = table.concat(keys, ",") .. "|" .. ctx.input.path
            end, { match = { "read_file", "edit_file" }, fields = { "tool", "input", "is_error" } })
            rb.on("tool.result", function(ctx) whole = ctx.output end, { fields = "output" })
            rb.on("tool.result", function(ctx) all = ctx.output .. "|" .. ctx.cwd end)
        "#,
        );
        rig.one_event_bus()
            .tool_result(&result_ctx("read_file", "text"))
            .await;
        assert_eq!(
            rig.global::<String>("seen"),
            "event,input,is_error,tool|a.rs"
        );
        assert_eq!(rig.global::<String>("whole"), "text");
        assert_eq!(rig.global::<String>("all"), "text|/work");
        // The filter reads the whole context: `tool` need not be a field.
        rig.one_event_bus()
            .tool_result(&result_ctx("shell", "text"))
            .await;
        assert_eq!(rig.global::<i64>("calls"), 1);
    }

    /// The shipped reminders plugin looks for instruction files when a file
    /// tool reaches into a directory: no other call, and never the output,
    /// crosses into its Lua.
    #[test]
    fn the_reminders_result_hook_gets_the_file_tools_and_no_output() {
        let host = crate::script::LuaHost::new().unwrap();
        host.load_bundled().unwrap();
        let hooks = host.hooks.table.lock().unwrap().data_hooks();
        let hook = hooks
            .iter()
            .find(|hook| {
                hook.meta().event == HookEvent::ToolResult
                    && hook.meta().owner == "plugin:reminders"
            })
            .expect("reminders registers a tool.result hook");
        let matcher = &hook.meta().matcher;
        for tool in ["read_file", "edit_file", "write_file"] {
            assert!(matcher.matches(&json!({ "tool": tool })), "{tool}");
        }
        assert!(!matcher.matches(&json!({"tool": "shell"})));
        let fields = hook.meta().fields.as_deref().expect("it names its fields");
        assert!(fields.iter().all(|field| field != "output"), "{fields:?}");
    }

    #[tokio::test]
    async fn fields_must_be_names() {
        let rig = Rig::new(TEST_BUDGET);
        for bad in ["3", "{ a = 'tool' }", "{ '' }", "{ 1 }"] {
            let error = rig
                .lua
                .load(format!(
                    "rb.on('tool.result', function() end, {{ fields = {bad} }})"
                ))
                .exec()
                .expect_err(bad);
            assert!(error.to_string().contains("`fields`"), "{bad}: {error}");
        }
    }

    /// The handlers of one event share one copy of its context, and a
    /// handler still sees what the ones before it changed.
    #[tokio::test]
    async fn a_shared_context_carries_the_changes_of_earlier_handlers() {
        let rig = Rig::new(TEST_BUDGET);
        rig.exec(
            r#"
            rb.on("tool.call", function(ctx)
                return { input = { command = ctx.input.command .. " --safe" } }
            end)
            rb.on("tool.call", function(ctx) rewritten = ctx.input.command end)
            rb.on("tool.call", function(ctx) still = ctx.input.command end)
            rb.on("tool.result", function(ctx) return { output = ctx.output .. "!" } end)
            rb.on("tool.result", function(ctx)
                patched = ctx.output .. "|" .. table.concat(ctx.modified_by, ",")
            end)
            rb.on("tool.result", function(ctx) return { output = ctx.output .. "?" } end)
            rb.on("tool.result", function(ctx) last = ctx.output end)
        "#,
        );
        assert_eq!(
            rig.one_event_bus()
                .tool_call(&tool_ctx("shell", json!({"command": "ls"})))
                .await,
            ToolVerdict::Rewrite {
                input: json!({"command": "ls --safe"})
            }
        );
        assert_eq!(rig.global::<String>("rewritten"), "ls --safe");
        assert_eq!(rig.global::<String>("still"), "ls --safe");
        let patch = rig
            .one_event_bus()
            .tool_result(&result_ctx("read_file", "out"))
            .await;
        assert_eq!(rig.global::<String>("patched"), "out!|user:tool.result:1");
        assert_eq!(rig.global::<String>("last"), "out!?");
        assert_eq!(patch.output.as_deref(), Some("out!?"));
    }

    #[tokio::test]
    async fn tool_call_can_rewrite_the_input_and_supply_a_result() {
        let rig = Rig::new(TEST_BUDGET);
        rig.exec(
            r#"
            rb.on("tool.call", function(ctx)
                if ctx.tool == "shell" then
                    return { input = { command = ctx.input.command .. " --safe" } }
                end
                if ctx.tool == "grep" then
                    return { result = { output = "cached", is_error = false } }
                end
            end)
        "#,
        );
        let bus = rig.bus();
        assert_eq!(
            bus.tool_call(&tool_ctx("shell", json!({"command": "ls"})))
                .await,
            ToolVerdict::Rewrite {
                input: json!({"command": "ls --safe"})
            }
        );
        assert_eq!(
            bus.tool_call(&tool_ctx("grep", json!({}))).await,
            ToolVerdict::Replace {
                output: "cached".into(),
                is_error: false
            }
        );
    }

    #[tokio::test]
    async fn a_handler_error_is_isolated_and_the_next_one_runs() {
        let rig = Rig::new(TEST_BUDGET);
        rig.exec(
            r#"
            rb.on("session.start", function(ctx) error("something broke") end)
            rb.on("session.start", function(ctx) second_fired = true end)
        "#,
        );
        let bus = rig.bus();
        bus.session_start(&start_ctx()).await;
        bus.settle().await;
        assert!(
            rig.global::<bool>("second_fired"),
            "second hook must fire after first errors"
        );
    }

    #[tokio::test]
    async fn unknown_event_name_rejected() {
        let rig = Rig::new(TEST_BUDGET);
        let result = rig
            .lua
            .load(r#"rb.on("bogus_event", function() end)"#)
            .exec();
        let msg = format!("{}", result.expect_err("an error"));
        assert!(
            msg.contains("unknown event"),
            "expected unknown event error, got: {msg}"
        );
    }

    #[tokio::test]
    async fn handlers_run_by_priority_then_registration_order() {
        let rig = Rig::new(TEST_BUDGET);
        rig.exec(
            r#"
            order = {}
            rb.on("turn.start", function() table.insert(order, "first") end)
            rb.on("turn.start", function() table.insert(order, "late") end, { priority = 90 })
            rb.on("turn.start", function() table.insert(order, "early") end, { priority = 10 })
            rb.on("turn.start", function() table.insert(order, "second") end)
        "#,
        );
        let bus = rig.bus();
        bus.turn_start(&TurnStartCtx {
            session_id: "s".into(),
            turn_id: "t".into(),
            origin: TurnOrigin::Client,
        })
        .await;
        bus.settle().await;
        let order: Vec<String> = rig.global("order");
        assert_eq!(order, ["early", "first", "second", "late"]);
    }

    #[tokio::test]
    async fn a_filter_keeps_a_handler_from_other_tools() {
        let rig = Rig::new(TEST_BUDGET);
        rig.exec(
            r#"
            rb.on("tool.call", function(ctx) return { deny = "only shell" } end,
                  { match = { tool = "shell" } })
        "#,
        );
        let bus = rig.bus();
        assert!(matches!(
            bus.tool_call(&tool_ctx("shell", json!({}))).await,
            ToolVerdict::Deny { .. }
        ));
        assert_eq!(
            bus.tool_call(&tool_ctx("grep", json!({}))).await,
            ToolVerdict::Proceed
        );
    }

    #[tokio::test]
    async fn a_guard_that_errors_denies_and_an_ordinary_hook_does_not() {
        let rig = Rig::new(TEST_BUDGET);
        rig.exec(
            r#"
            rb.on("tool.call", function(ctx) error("ordinary") end)
        "#,
        );
        assert_eq!(
            rig.bus().tool_call(&tool_ctx("shell", json!({}))).await,
            ToolVerdict::Proceed
        );
        rig.exec(
            r#"
            rb.on("tool.call", function(ctx) error("guarded") end, { guard = true })
        "#,
        );
        match rig.bus().tool_call(&tool_ctx("shell", json!({}))).await {
            ToolVerdict::Deny { reason } => assert!(reason.contains("guarded"), "{reason}"),
            other => panic!("expected a deny, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn off_and_remove_unregister_a_handler() {
        let rig = Rig::new(TEST_BUDGET);
        rig.exec(
            r#"
            local a = rb.on("tool.call", function() return { deny = "a" } end)
            local b = rb.on("tool.call", function() return { deny = "b" } end, { id = "named" })
            assert(a.id == "user:tool.call:1", a.id)
            assert(b.id == "named")
            rb.off(a)
            assert(#rb.hooks.list("tool.call") == 1)
            b:remove()
            assert(#rb.hooks.list() == 0)
        "#,
        );
        assert_eq!(
            rig.bus().tool_call(&tool_ctx("shell", json!({}))).await,
            ToolVerdict::Proceed
        );
    }

    #[tokio::test]
    async fn hooks_list_reports_each_handler() {
        let rig = Rig::new(TEST_BUDGET);
        rig.exec(
            r#"
            rb.on("tool.call", function() end, { priority = 7, guard = true, id = "g" })
            rb.on("session.start", function() end)
            local rows = rb.hooks.list()
            assert(#rows == 2)
            -- sorted by priority, so the priority 7 handler comes first
            assert(rows[1].id == "g" and rows[1].event == "tool.call"
                and rows[1].priority == 7 and rows[1].guard == true
                and rows[1].owner == "user" and rows[1].disabled == false)
            assert(rows[2].event == "session.start" and rows[2].priority == 50)
        "#,
        );
    }

    #[tokio::test]
    async fn register_command_adds_a_command_hook_with_the_callers_origin() {
        let rig = Rig::new(TEST_BUDGET);
        *rig.api.owner.lock().unwrap() = "project".to_string();
        rig.exec(
            r#"
            rb.hooks.register_command({
                id = "from-file", event = "tool.call", match = { tool = "shell" },
                command = { "sh", "-c", "cat > /dev/null; echo '{\"deny\": \"from a command\"}'" },
            })
            local rows = rb.hooks.list("tool.call")
            assert(#rows == 1 and rows[1].id == "from-file" and rows[1].owner == "project")
            assert(not pcall(rb.hooks.register_command, { event = "nope", command = { "x" } }))
        "#,
        );
        assert_eq!(
            rig.bus().tool_call(&tool_ctx("shell", json!({}))).await,
            ToolVerdict::Deny {
                reason: "from a command".into()
            }
        );
        assert_eq!(
            rig.bus().tool_call(&tool_ctx("grep", json!({}))).await,
            ToolVerdict::Proceed
        );
    }

    #[tokio::test]
    async fn a_duplicate_id_is_refused() {
        let rig = Rig::new(TEST_BUDGET);
        rig.exec(r#"rb.on("tool.call", function() end, { id = "same" })"#);
        let result = rig
            .lua
            .load(r#"rb.on("tool.result", function() end, { id = "same" })"#)
            .exec();
        assert!(format!("{}", result.expect_err("an error")).contains("already registered"));
    }

    /// A handler's wall clock has a ceiling: an active one holds up its turn
    /// for as long as it runs (plugins 8.3).
    #[tokio::test]
    async fn timeout_ms_is_capped_at_a_minute() {
        let rig = Rig::new(TEST_BUDGET);
        rig.exec(
            r#"
            rb.on("tool.call", function() end, { id = "long", timeout_ms = 600000 })
            rb.on("tool.call", function() end, { id = "short", timeout_ms = 250 })
            "#,
        );
        let table = rig.api.table.lock().unwrap();
        let timeouts: Vec<(&str, Duration)> = table
            .metas(None)
            .into_iter()
            .map(|meta| (meta.id.as_str(), meta.timeout))
            .collect();
        assert_eq!(
            timeouts,
            [
                ("long", MAX_LUA_TIMEOUT),
                ("short", Duration::from_millis(250))
            ]
        );
    }

    #[tokio::test]
    async fn the_owner_follows_the_file_being_loaded() {
        let rig = Rig::new(TEST_BUDGET);
        *rig.api.owner.lock().unwrap() = "project".to_string();
        rig.exec(
            r#"
            local h = rb.on("tool.call", function() end)
            assert(h.id == "project:tool.call:1", h.id)
        "#,
        );
    }

    #[tokio::test]
    async fn result_patches_come_back_with_their_owner() {
        let rig = Rig::new(TEST_BUDGET);
        rig.exec(
            r#"
            rb.on("tool.result", function(ctx)
                seen_status = ctx.is_error and "error" or "success"
                return { append = "checked", annotation = "for you" }
            end)
        "#,
        );
        let patch = rig
            .bus()
            .tool_result(&ToolResultCtx {
                call: tool_ctx("shell", json!({})).call,
                output: "out".into(),
                is_error: false,
                duration_ms: 3,
                truncated: false,
                modified_by: vec![],
            })
            .await;
        assert_eq!(patch.append.as_deref(), Some("[user] checked"));
        assert_eq!(patch.annotation.as_deref(), Some("for you"));
        assert_eq!(patch.owners, ["user:tool.result:1"]);
        assert_eq!(rig.global::<String>("seen_status"), "success");
    }

    // -----------------------------------------------------------------------
    // Deadline pre-emption (issue #58)
    // -----------------------------------------------------------------------

    /// A `tool.call` hook stuck in an infinite loop must be pre-empted by the
    /// instruction-count deadline and fail open (`Proceed`) rather than hanging
    /// the tool call forever. The work runs on a spawned thread guarded by an
    /// outer `recv_timeout`, so a regression (hook not firing) fails the test
    /// instead of wedging the whole suite.
    #[test]
    fn runaway_tool_call_hook_times_out_and_fails_open() {
        use std::sync::mpsc;

        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime");
            runtime.block_on(async {
                // Short-but-nonzero budget: long enough that the loop actually
                // starts, so it is the instruction hook that stops it.
                let rig = Rig::new(Duration::from_millis(50));
                rig.exec(r#"rb.on("tool.call", function(ctx) while true do end end)"#);
                let verdict = rig.bus().tool_call(&tool_ctx("shell", json!({}))).await;
                let _ = tx.send(verdict);
            });
        });

        match rx.recv_timeout(Duration::from_secs(10)) {
            Ok(verdict) => assert_eq!(
                verdict,
                ToolVerdict::Proceed,
                "a timed-out tool.call hook must fail open, not deny"
            ),
            Err(_) => {
                panic!("runaway tool.call hook was not pre-empted within 10s (hook not firing)")
            }
        }
    }

    /// Regression for the per-thread count hook of mlua 0.10: a coroutine a
    /// handler creates dropped the deadline on its first tick, so
    /// `coroutine.wrap(function() while true do end end)()` pinned the thread.
    #[test]
    fn a_runaway_coroutine_in_a_handler_hits_the_deadline() {
        use std::sync::mpsc;

        for body in [
            "coroutine.wrap(function() while true do end end)()",
            "coroutine.wrap(function() coroutine.wrap(function() while true do end end)() end)()",
        ] {
            let (tx, rx) = mpsc::channel();
            std::thread::spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("runtime");
                runtime.block_on(async {
                    let rig = Rig::new(Duration::from_millis(50));
                    rig.exec(&format!(
                        "rb.on('tool.call', function(ctx) {body} end, {{ guard = true }})"
                    ));
                    let verdict = rig.bus().tool_call(&tool_ctx("shell", json!({}))).await;
                    let _ = tx.send(verdict);
                });
            });
            match rx.recv_timeout(Duration::from_secs(10)) {
                Ok(verdict) => assert!(
                    matches!(verdict, ToolVerdict::Deny { .. }),
                    "{body}: {verdict:?}"
                ),
                Err(_) => panic!("{body}: the coroutine escaped the deadline"),
            }
        }
    }

    /// A runaway guard fails closed: the timeout is a deny.
    #[test]
    fn a_runaway_guard_hook_denies() {
        use std::sync::mpsc;

        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime");
            runtime.block_on(async {
                let rig = Rig::new(Duration::from_millis(50));
                rig.exec(
                    r#"rb.on("tool.call", function(ctx) while true do end end, { guard = true })"#,
                );
                let verdict = rig.bus().tool_call(&tool_ctx("shell", json!({}))).await;
                let _ = tx.send(verdict);
            });
        });
        match rx.recv_timeout(Duration::from_secs(10)) {
            Ok(verdict) => assert!(matches!(verdict, ToolVerdict::Deny { .. }), "{verdict:?}"),
            Err(_) => panic!("runaway guard hook was not pre-empted within 10s"),
        }
    }

    /// A cheap `tool.call` hook that finishes well inside its budget must be
    /// unaffected by the deadline mechanism, even under a short budget.
    #[tokio::test]
    async fn fast_tool_call_hook_unaffected_by_deadline() {
        let rig = Rig::new(Duration::from_millis(50));
        rig.exec(
            r#"
            rb.on("tool.call", function(ctx)
                if ctx.tool == "write_file" then return { deny = "no writes" } end
            end)
        "#,
        );
        let bus = rig.bus();
        assert!(matches!(
            bus.tool_call(&tool_ctx("write_file", json!({}))).await,
            ToolVerdict::Deny { .. }
        ));
        assert_eq!(
            bus.tool_call(&tool_ctx("shell", json!({}))).await,
            ToolVerdict::Proceed
        );
    }

    /// A timed-out hook must not deny even when the body *would* have
    /// returned a deny had it finished, and a hook after it still runs.
    #[test]
    fn timed_out_tool_call_does_not_deny_and_the_next_hook_runs() {
        use std::sync::mpsc;

        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime");
            runtime.block_on(async {
                let rig = Rig::new(Duration::from_millis(50));
                rig.exec(
                    r#"
                    rb.on("tool.call", function(ctx)
                        while true do end
                        return { deny = "x" }  -- unreachable: proves a timeout can't deny
                    end)
                    rb.on("tool.call", function(ctx) second_ran = true end)
                "#,
                );
                let verdict = rig.bus().tool_call(&tool_ctx("shell", json!({}))).await;
                let second_ran: bool = rig.lua.globals().get("second_ran").unwrap_or(false);
                let _ = tx.send((verdict, second_ran));
            });
        });
        match rx.recv_timeout(Duration::from_secs(10)) {
            Ok((verdict, second_ran)) => {
                assert_eq!(verdict, ToolVerdict::Proceed);
                assert!(second_ran, "a hook after the timed-out one must still run");
            }
            Err(_) => panic!("timed-out tool.call hook was not pre-empted within 10s"),
        }
    }

    #[tokio::test]
    async fn a_null_in_a_tool_input_reaches_the_handler_as_the_sentinel() {
        let rig = Rig::new(TEST_BUDGET);
        rb_lua::base::install(&rig.lua).expect("core bindings");
        rig.exec(
            r#"
            rb.on("tool.call", function(ctx)
                seen = ctx.input.cwd == rb.json.null and #ctx.input.args == 2
            end)
        "#,
        );
        let _ = rig
            .bus()
            .tool_call(&tool_ctx(
                "shell",
                json!({"cwd": null, "args": ["a", null]}),
            ))
            .await;
        assert!(rig.global::<bool>("seen"));
    }
}
