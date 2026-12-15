//! `rb.spawn` (`lua-api.md` 12.1): where child agents run, and starting one
//! from a script.
//!
//! A backend is a Lua `start` function that gets the plan the engine decided
//! (`authorize_spawn`) and returns the handle of a child it started
//! somewhere: `wait`, `cancel` and an optional `events` feed. The engine runs
//! it through the [`SpawnBackend`] seam ([`LuaBackend`]), so depth, allow
//! list and mode limits were decided before any Lua runs. A backend that
//! runs the child as a `rustbucket run` process starts it with `rb.process.spawn`
//! and passes `--agent <name> --child`.
//!
//! The default backend is the one `set_default` named, the user's claim over
//! a plugin's. An agent that names a `backend` in its definition runs there
//! instead, and `rb.spawn.run` can name one for a single run.

use super::authority::Caller;
use super::host::Bridge;
use super::{callback_session, fail};
use crate::script::actor::ActorLink;
use crate::spawn::{ChildOutcome, ChildRun, SpawnBackend};
use mlua::{Function, Lua, MultiValue, Table, Value};
use rb_agent::agents::ChildPlan;
use rb_lua::CallbackTable;
use rb_lua::actor::{CallError, Callback};
use rb_lua::attribution::{Owner, Root};
use rb_lua::doc::{FnDoc, Phase, VmKind, bind};
use rb_schema::plugin::GrantKind;
use rb_schema::transcript::AgentNoticeStatus;
use rb_schema::usage::Usage;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// The name of the backend that runs a child as a session of this engine.
pub const IN_PROCESS: &str = "in-process";

/// How long a backend's `start` may take.
const START_TIMEOUT: Duration = Duration::from_secs(300);
/// How long a child a backend was told to cancel may take to end.
const CANCEL_GRACE: Duration = Duration::from_secs(10);
/// A child's `wait` has no limit of its own: the agent's turn limits and the
/// user's cancel end a run. This only keeps the future finite.
const WAIT_LIMIT: Duration = Duration::from_secs(7 * 24 * 3600);

struct BackendDef {
    owner: Owner,
    description: Option<String>,
    start: String,
}

#[derive(Default)]
struct State {
    backends: BTreeMap<String, BackendDef>,
    /// Who named which backend the default, in the order they did.
    claims: Vec<(Owner, String)>,
}

/// The backends one VM registered.
pub struct SpawnApi {
    state: Mutex<State>,
    callbacks: Arc<Mutex<CallbackTable>>,
    actor: ActorLink,
    frozen: AtomicBool,
    budget_ms: Arc<AtomicU64>,
    runs: AtomicU64,
}

/// A backend as the engine picks it.
pub enum Chosen {
    /// The child runs as a session of this engine, or on the backend the
    /// host set.
    InProcess,
    Lua(Arc<LuaBackend>),
}

impl SpawnApi {
    pub fn new(actor: ActorLink, budget_ms: Arc<AtomicU64>) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(State::default()),
            callbacks: Arc::new(Mutex::new(CallbackTable::new())),
            actor,
            frozen: AtomicBool::new(false),
            budget_ms,
            runs: AtomicU64::new(0),
        })
    }

    pub fn freeze(&self) {
        self.frozen.store(true, Ordering::SeqCst);
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The default backend's name: the user's or the project's claim, else
    /// the plugin's. Resolve refuses the `spawn_backend` grant to every
    /// plugin when two enabled ones declare it, unless `claims` names one
    /// (plugins 3.5), so at most one plugin gets here.
    fn default_name(&self) -> Option<String> {
        let state = self.lock();
        let claim = state
            .claims
            .iter()
            .rev()
            .find(|(owner, _)| !owner.is_plugin())
            .or_else(|| state.claims.last());
        claim.map(|(_, name)| name.clone())
    }

    /// The backend a spawn runs on: `explicit` (one run's choice), else the
    /// agent's own, else the default. `None` of all is the engine's.
    pub fn choose(
        self: &Arc<Self>,
        explicit: Option<&str>,
        agent: Option<&str>,
    ) -> Result<Chosen, String> {
        let wanted = explicit
            .map(str::to_string)
            .or_else(|| agent.map(str::to_string))
            .or_else(|| self.default_name());
        let Some(name) = wanted else {
            return Ok(Chosen::InProcess);
        };
        if name == IN_PROCESS {
            return Ok(Chosen::InProcess);
        }
        let state = self.lock();
        match state.backends.get(&name) {
            Some(def) => Ok(Chosen::Lua(Arc::new(LuaBackend {
                api: self.clone(),
                name,
                owner: def.owner.clone(),
                start: def.start.clone(),
            }))),
            None => {
                let known: Vec<&str> = state.backends.keys().map(String::as_str).collect();
                Err(format!(
                    "no spawn backend named {name:?} (known: {IN_PROCESS}{}{})",
                    if known.is_empty() { "" } else { ", " },
                    known.join(", ")
                ))
            }
        }
    }

    fn budget(&self) -> Duration {
        Duration::from_millis(self.budget_ms.load(Ordering::Relaxed))
    }
}

/// A backend a script registered, as the engine runs it.
pub struct LuaBackend {
    api: Arc<SpawnApi>,
    name: String,
    owner: Owner,
    start: String,
}

fn plan_table(lua: &Lua, plan: &ChildPlan) -> mlua::Result<Table> {
    let table = lua.create_table()?;
    table.set("agent", plan.agent.name.as_str())?;
    table.set("task", plan.task.as_str())?;
    table.set("cwd", plan.cwd.to_string_lossy().into_owned())?;
    table.set("provider", plan.provider.as_str())?;
    table.set("model", plan.model.as_str())?;
    table.set("effort", plan.effort.map(|level| level.as_str()))?;
    table.set("mode", plan.mode.as_str())?;
    // No `tools` field: every tool is visible.
    if let Some(tools) = &plan.visible_tools {
        table.set("tools", tools.clone())?;
    }
    table.set("depth_remaining", plan.remaining_depth)?;
    table.set("child_session_id", plan.child_session_id.as_str())?;
    // The schema the child's result must follow, when the spawn asked for
    // one: a backend that runs a real child hands it the `submit_result`
    // contract.
    if let Some(schema) = &plan.output_schema {
        table.set("output_schema", rb_lua::json::to_lua(lua, schema)?)?;
    }
    let lineage = lua.create_table()?;
    lineage.set("parent_session_id", plan.lineage.parent_session_id.as_str())?;
    lineage.set("root_session_id", plan.lineage.root_session_id.as_str())?;
    let mut chain = vec![plan.lineage.root_session_id.clone()];
    if plan.lineage.parent_session_id != plan.lineage.root_session_id {
        chain.push(plan.lineage.parent_session_id.clone());
    }
    lineage.set("chain", chain)?;
    lineage.set("depth", plan.lineage.depth)?;
    table.set("lineage", lineage)?;
    Ok(table)
}

/// The `SpawnResult` a backend's `wait` returned.
fn read_outcome(value: Value) -> Result<ChildOutcome, String> {
    let Value::Table(table) = value else {
        return Err("wait must return a result table".to_string());
    };
    let known = [
        "text",
        "value",
        "is_error",
        "usage",
        "session_ref",
        "result",
    ];
    for pair in table.pairs::<Value, Value>() {
        let (key, _) = pair.map_err(|e| e.to_string())?;
        let ok = matches!(&key, Value::String(k) if k.to_str().is_ok_and(|k| known.contains(&&*k)));
        if !ok {
            return Err(format!(
                "the result has an unknown key {}",
                key.to_string().unwrap_or_default()
            ));
        }
    }
    let output = table
        .get::<Option<String>>("text")
        .map_err(|_| "text must be a string".to_string())?
        .unwrap_or_default();
    let is_error = table
        .get::<Option<bool>>("is_error")
        .map_err(|_| "is_error must be a boolean".to_string())?
        .unwrap_or(false);
    let mut usage = Usage::default();
    if let Some(row) = table
        .get::<Option<Table>>("usage")
        .map_err(|_| "usage must be a table".to_string())?
    {
        let count = |key: &str| -> Result<Option<u32>, String> {
            row.get::<Option<i64>>(key)
                .map_err(|_| format!("usage.{key} must be an integer"))
                .map(|n| n.map(|n| u32::try_from(n.max(0)).unwrap_or(u32::MAX)))
        };
        usage.input_tokens = count("input_tokens")?.unwrap_or(0);
        usage.output_tokens = count("output_tokens")?.unwrap_or(0);
        usage.cache_read_tokens = count("cache_read_tokens")?;
        usage.cache_creation_tokens = count("cache_write_tokens")?;
    }
    // The object a backend's child recorded through its own submit step,
    // when the spawn asked for a schema. The daemon validates it against
    // that schema before the parent reads it.
    let result = match table
        .get::<Value>("result")
        .map_err(|_| "result must be a table".to_string())?
    {
        Value::Nil => None,
        value @ Value::Table(_) => Some(
            rb_lua::json::from_lua(&value).map_err(|e| format!("result must be JSON data: {e}"))?,
        ),
        _ => return Err("result must be a table".to_string()),
    };
    Ok(ChildOutcome {
        status: if is_error {
            AgentNoticeStatus::Failed
        } else {
            AgentNoticeStatus::Completed
        },
        output,
        result,
        usage,
    })
}

#[async_trait::async_trait]
impl SpawnBackend for LuaBackend {
    fn name(&self) -> &str {
        &self.name
    }

    async fn start(
        &self,
        plan: ChildPlan,
        claim: crate::spawn::SpawnClaim,
        cancel: CancellationToken,
    ) -> anyhow::Result<Box<dyn ChildRun>> {
        let api = &self.api;
        let session = plan.lineage.parent_session_id.clone();
        let parent = session.clone();
        let label = format!("spawn backend {}", self.name);
        let spec = Callback {
            label: label.clone(),
            root: Root::new(self.owner.clone(), label.clone()),
            session: Some(session.clone()),
            user_started: false,
            budget: api.budget(),
            exceeded: "spawn backend budget exceeded",
        };
        let run_id = api.runs.fetch_add(1, Ordering::SeqCst);
        let ids = RunIds {
            wait: format!("spawn-run:{run_id}:wait"),
            cancel: format!("spawn-run:{run_id}:cancel"),
        };
        let callbacks = api.callbacks.clone();
        let start_id = self.start.clone();
        let child_id = plan.child_session_id.clone();
        let cwd = plan.cwd.to_string_lossy().into_owned();
        let token = api.actor.scopes().callback_token(Some(&session), false);
        let stop = cancel.clone();
        let (prepare_ids, convert_ids) = (ids.clone(), ids.clone());
        let (prepare_callbacks, convert_callbacks) = (callbacks.clone(), callbacks.clone());
        let started = api
            .actor
            .call(
                spec,
                token,
                START_TIMEOUT,
                move |lua| {
                    let start = prepare_callbacks
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .function(lua, &start_id)?
                        .ok_or_else(|| {
                            mlua::Error::RuntimeError("the backend's start function is gone".into())
                        })?;
                    let ctx = lua.create_table()?;
                    ctx.set("session_id", session.as_str())?;
                    ctx.set("child_session_id", child_id.as_str())?;
                    ctx.set("cwd", cwd.as_str())?;
                    ctx.set(
                        "cancelled",
                        lua.create_function(move |_, ()| Ok(stop.is_cancelled()))?,
                    )?;
                    let _ = &prepare_ids;
                    Ok((
                        start,
                        MultiValue::from_vec(vec![
                            Value::Table(plan_table(lua, &plan)?),
                            Value::Table(ctx),
                        ]),
                    ))
                },
                move |lua, values| {
                    let Value::Table(handle) = rb_lua::actor::first(values) else {
                        return Err(fail("rb.spawn", "start must return the handle table"));
                    };
                    let mut table = convert_callbacks.lock().unwrap_or_else(|e| e.into_inner());
                    for (key, id, required) in [
                        ("wait", &convert_ids.wait, true),
                        ("cancel", &convert_ids.cancel, false),
                    ] {
                        match handle.get::<Value>(key)? {
                            Value::Function(function) => {
                                table.register(lua, id.as_str(), function)?;
                            }
                            Value::Nil if !required => {}
                            _ => {
                                return Err(fail(
                                    "rb.spawn",
                                    format!("the handle's {key} must be a function"),
                                ));
                            }
                        }
                    }
                    for pair in handle.pairs::<Value, Value>() {
                        let (key, _) = pair?;
                        let known = matches!(&key, Value::String(k)
                            if matches!(&*k.to_str()?, "wait" | "cancel" | "events"));
                        if !known {
                            return Err(fail(
                                "rb.spawn",
                                format!("the handle has an unknown key {}", key.to_string()?),
                            ));
                        }
                    }
                    Ok(())
                },
            )
            .await;
        match started {
            Ok(()) => Ok(Box::new(LuaRun {
                api: api.clone(),
                backend: self.name.clone(),
                owner: self.owner.clone(),
                parent,
                ids,
                cancel,
                // The child's session is held until this run of it ends:
                // the handle is what the run's life is.
                claim: Some(claim),
                waited: false,
            })),
            Err(e) => Err(anyhow::anyhow!("{}", clean(&e))),
        }
    }
}

/// What a Lua error says, without the traceback and the prefix mlua adds:
/// the text goes to the model as the child's result.
fn clean(error: &CallError) -> String {
    let text = error.to_string();
    let text = text.split("\nstack traceback:").next().unwrap_or(&text);
    text.strip_prefix("runtime error: ")
        .unwrap_or(text)
        .to_string()
}

#[derive(Clone)]
struct RunIds {
    wait: String,
    cancel: String,
}

/// A child a Lua backend started.
struct LuaRun {
    api: Arc<SpawnApi>,
    backend: String,
    owner: Owner,
    parent: String,
    ids: RunIds,
    cancel: CancellationToken,
    /// The child's session claim, released when the run of it ends: this
    /// handle is dropped at the end of `wait`, or when the run is given up
    /// on before that.
    claim: Option<crate::spawn::SpawnClaim>,
    waited: bool,
}

impl LuaRun {
    fn spec(&self, what: &str) -> Callback {
        let label = format!("spawn backend {} {what}", self.backend);
        Callback {
            label: label.clone(),
            root: Root::new(self.owner.clone(), label),
            session: Some(self.parent.clone()),
            user_started: false,
            budget: self.api.budget(),
            exceeded: "spawn backend budget exceeded",
        }
    }

    /// Call the handle's `cancel`, when it has one.
    fn stop(&self) -> impl std::future::Future<Output = Result<(), CallError>> + Send + 'static {
        let callbacks = self.api.callbacks.clone();
        let id = self.ids.cancel.clone();
        self.api.actor.call(
            self.spec("cancel"),
            CancellationToken::new(),
            CANCEL_GRACE,
            move |lua| {
                let function = callbacks
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .function(lua, &id)?;
                match function {
                    Some(function) => Ok((function, MultiValue::new())),
                    None => Ok((lua.create_function(|_, ()| Ok(()))?, MultiValue::new())),
                }
            },
            |_, _| Ok(()),
        )
    }

    fn forget(&self) {
        let mut table = self.api.callbacks.lock().unwrap_or_else(|e| e.into_inner());
        table.remove(&self.ids.wait);
        table.remove(&self.ids.cancel);
    }
}

impl Drop for LuaRun {
    fn drop(&mut self) {
        if !self.waited
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            let stop = self.stop();
            runtime.spawn(async move {
                let _ = stop.await;
            });
        }
        self.forget();
    }
}

#[async_trait::async_trait]
impl ChildRun for LuaRun {
    async fn wait(mut self: Box<Self>) -> ChildOutcome {
        self.waited = true;
        // Hold the claim for the length of the wait, so it releases — once
        // — when this run of the child ends, not when the registry last
        // looked at the handle.
        let _claim = self.claim.take();
        let callbacks = self.api.callbacks.clone();
        let id = self.ids.wait.clone();
        let own = CancellationToken::new();
        let waiting = self.api.actor.call(
            self.spec("wait"),
            own.clone(),
            WAIT_LIMIT,
            move |lua| {
                let function = callbacks
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .function(lua, &id)?
                    .ok_or_else(|| {
                        mlua::Error::RuntimeError("the handle's wait function is gone".into())
                    })?;
                Ok((function, MultiValue::new()))
            },
            |_, values| Ok(read_outcome(rb_lua::actor::first(values))),
        );
        tokio::pin!(waiting);
        let backend = self.backend.clone();
        let mut cancelled = false;
        let result = tokio::select! {
            result = &mut waiting => result,
            () = self.cancel.cancelled() => {
                cancelled = true;
                if let Err(e) = self.stop().await {
                    tracing::warn!(backend = %backend, "a spawn backend's cancel failed: {}", clean(&e));
                }
                match tokio::time::timeout(CANCEL_GRACE, &mut waiting).await {
                    Ok(result) => result,
                    Err(_) => {
                        own.cancel();
                        Err(CallError::Cancelled)
                    }
                }
            }
        };
        match result {
            Ok(Ok(mut outcome)) => {
                if cancelled {
                    outcome.status = AgentNoticeStatus::Cancelled;
                }
                outcome
            }
            Ok(Err(reason)) => ChildOutcome {
                status: AgentNoticeStatus::Failed,
                output: format!("the spawn backend {backend} returned a bad result: {reason}"),
                result: None,
                usage: Usage::default(),
            },
            Err(CallError::Cancelled) => ChildOutcome {
                status: AgentNoticeStatus::Cancelled,
                output: "The child agent was cancelled.".to_string(),
                result: None,
                usage: Usage::default(),
            },
            Err(e) => ChildOutcome {
                status: if cancelled {
                    AgentNoticeStatus::Cancelled
                } else {
                    AgentNoticeStatus::Failed
                },
                output: format!("the spawn backend {backend} failed: {}", clean(&e)),
                result: None,
                usage: Usage::default(),
            },
        }
    }
}

fn valid_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'.' | b'-')
        })
}

fn needs_grant(lua: &Lua, caller: &Caller, what: &str) -> mlua::Result<()> {
    match caller.lacking(lua, GrantKind::SpawnBackend, None) {
        Some(plugin) => Err(fail(
            what,
            format!("plugin {plugin} needs the spawn_backend grant"),
        )),
        None => Ok(()),
    }
}

pub fn install(lua: &Lua, api: Arc<SpawnApi>, bridge: Arc<Bridge>) -> mlua::Result<()> {
    let ns = super::child_table(&rb_lua::rb_table(lua)?, lua, "spawn")?;
    let vms = [VmKind::Session];

    let registry = api.clone();
    bind(
        lua,
        &ns,
        FnDoc::sig(
            "rb.spawn.register_backend",
            "fun(name: string, spec: { description: string?, start: fun(plan: table, ctx: table): table })",
            "Register a backend that runs child agents. `start` gets the plan the engine decided (`agent`, `task`, `cwd`, `provider`, `model`, `effort?`, `mode`, `tools`, `depth_remaining`, `lineage`, `child_session_id`, `output_schema?`) and a `ctx` (`session_id`, `child_session_id`, `cwd`, `cancelled()`), may wait, and returns `{ wait = fn, cancel = fn? }`. `wait` returns `{ text, is_error?, usage?, session_ref?, value?, result? }` — `result` is the object the child recorded through its submit step, which the daemon validates against the plan's `output_schema`. A backend that runs the child as a `rustbucket run` process passes `--agent <name> --child`. A plugin needs the `spawn_backend` grant.",
        )
        .phase(Phase::Reg)
        .grant("spawn_backend")
        .vms(&vms),
        move |lua, (name, spec): (String, Table)| {
            let what = "rb.spawn.register_backend";
            let caller = Caller::registering(lua, what)?;
            if registry.frozen.load(Ordering::SeqCst) {
                return Err(fail(what, "registry frozen: use /reload"));
            }
            if !valid_name(&name) {
                return Err(fail(what, "a name is 1 to 64 characters of a-z, 0-9, _, . and -"));
            }
            if name == IN_PROCESS {
                return Err(fail(what, format!("{IN_PROCESS} is the built-in backend")));
            }
            needs_grant(lua, &caller, what)?;
            let mut description = None;
            let mut start: Option<Function> = None;
            for pair in spec.pairs::<Value, Value>() {
                let (key, value) = pair?;
                let Value::String(key) = key else {
                    return Err(fail(what, "the spec has a key that is not a name"));
                };
                match (&*key.to_str()?, value) {
                    ("description", Value::String(text)) => {
                        description = Some(text.to_str()?.to_string());
                    }
                    ("description", _) => return Err(fail(what, "description must be a string")),
                    ("start", Value::Function(function)) => start = Some(function),
                    ("start", _) => return Err(fail(what, "start must be a function")),
                    (other, _) => {
                        return Err(fail(
                            what,
                            format!("unknown key {other:?} (known: description, start)"),
                        ));
                    }
                }
            }
            let start = start.ok_or_else(|| fail(what, "start is required"))?;
            let owner = match caller.owner() {
                Owner::Host => Owner::User,
                other => other.clone(),
            };
            let mut state = registry.lock();
            if let Some(held) = state.backends.get(&name) {
                return Err(fail(
                    what,
                    format!("backend {name} is already registered by {}", held.owner.key()),
                ));
            }
            let id = format!("spawn-backend:{name}:start");
            registry
                .callbacks
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .register(lua, id.as_str(), start)?;
            state.backends.insert(
                name,
                BackendDef {
                    owner,
                    description,
                    start: id,
                },
            );
            Ok(())
        },
    )?;

    let registry = api.clone();
    bind(
        lua,
        &ns,
        FnDoc::sig(
            "rb.spawn.set_default",
            "fun(name: string)",
            "Make a backend the one agents run on when they name none. The user's claim beats a plugin's. A plugin needs the `spawn_backend` grant.",
        )
        .phase(Phase::Reg)
        .grant("spawn_backend")
        .vms(&vms),
        move |lua, name: String| {
            let what = "rb.spawn.set_default";
            let caller = Caller::registering(lua, what)?;
            if registry.frozen.load(Ordering::SeqCst) {
                return Err(fail(what, "registry frozen: use /reload"));
            }
            needs_grant(lua, &caller, what)?;
            let owner = match caller.owner() {
                Owner::Host => Owner::User,
                other => other.clone(),
            };
            let mut state = registry.lock();
            if name != IN_PROCESS && !state.backends.contains_key(&name) {
                return Err(fail(what, format!("no spawn backend named {name:?} is registered")));
            }
            state.claims.retain(|(held, _)| *held != owner);
            state.claims.push((owner, name));
            Ok(())
        },
    )?;

    let registry = api.clone();
    bind(
        lua,
        &ns,
        FnDoc::sig(
            "rb.spawn.list_backends",
            "fun(): { name: string, owner: string, default: boolean, description: string? }[]",
            "The backends: `in-process` first, then the registered ones by name.",
        )
        .vms(&vms),
        move |lua, ()| {
            let default = registry
                .default_name()
                .unwrap_or_else(|| IN_PROCESS.to_string());
            let state = registry.lock();
            let out = lua.create_table()?;
            let row = |name: &str, owner: &str, description: Option<&str>| -> mlua::Result<Table> {
                let row = lua.create_table()?;
                row.set("name", name)?;
                row.set("owner", owner)?;
                row.set("default", name == default)?;
                row.set("description", description)?;
                Ok(row)
            };
            out.push(row(
                IN_PROCESS,
                "builtin",
                Some("a session of this daemon"),
            )?)?;
            for (name, def) in &state.backends {
                out.push(row(name, &def.owner.key(), def.description.as_deref())?)?;
            }
            Ok(out)
        },
    )?;

    let run = rb_lua::actor::waiting_function(
        lua,
        "rb.spawn.run",
        move |lua, (agent, task, opts): (String, String, Option<Table>)| {
            let what = "rb.spawn.run";
            let session = callback_session(lua, what)?;
            let mut request = super::host::SpawnRun {
                agent,
                task,
                owner: Caller::now(lua).key(),
                ..Default::default()
            };
            for (key, value) in super::options(
                what,
                opts,
                &["cwd", "model", "effort", "backend", "mode", "output_schema"],
            )? {
                if key == "output_schema" {
                    if !matches!(value, Value::Table(_)) {
                        return Err(fail(what, "option output_schema must be a table"));
                    }
                    let mut schema = rb_lua::json::from_lua(&value)
                        .map_err(|e| fail(what, format!("output_schema is not JSON data: {e}")))?;
                    // Lua has one empty table where JSON has `{}` and `[]`:
                    // the schema's own empty tables become the arrays the
                    // subset checker reads.
                    rb_tools::schema_check::normalize(&mut schema);
                    request.output_schema = Some(schema);
                    continue;
                }
                let Value::String(text) = &value else {
                    return Err(fail(what, format!("option {key} must be a string")));
                };
                let text = text.to_str()?.to_string();
                match key.as_str() {
                    "cwd" => request.cwd = Some(text),
                    "model" => request.model = Some(text),
                    "effort" => {
                        request.effort = Some(
                            rb_schema::model::ReasoningEffort::parse(&text).ok_or_else(|| {
                                fail(
                                    what,
                                    "option effort must be off, low, medium, high, xhigh or max",
                                )
                            })?,
                        );
                    }
                    "backend" => request.backend = Some(text),
                    _ => request.mode = Some(text),
                }
            }
            let host = bridge.get(what)?;
            let run = host.spawn_run(&session, request);
            Ok(run)
        },
    )?;
    ns.set("run", run)?;
    rb_lua::doc::register(
        lua,
        FnDoc::sig(
            "rb.spawn.run",
            "fun(agent: string, task: string, opts: { cwd: string?, model: string?, effort: rb.ReasoningEffort?, backend: string?, mode: string?, output_schema: table? }?): { text: string, is_error: boolean, child_session_id: string, agent: string, result: table? }",
            "Run a child agent of the callback's session and wait for its last reply. Optional `effort` chooses off, low, medium, high, xhigh or max, subject to model limits. With `output_schema` (a JSON Schema object), the child gets the `submit_result` tool and a valid answer lands in `result` as a table; the spawn is refused when the schema does not pass the checker. Depth, allow list and mode limits hold as for the model's own `spawn`. A refused spawn raises. Only inside a callback.",
        )
        .phase(Phase::Run)
        .is_async()
        .vms(&vms),
    )?;
    Ok(())
}
