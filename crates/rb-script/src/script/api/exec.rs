//! `rb.exec` (`lua-api.md` 12.2): wrappers that rewrite every process the
//! session starts.
//!
//! A sandbox launcher is a wrapper: an argv prefix and some variables. The
//! session's `Exec` (`rb_tools::exec`) asks the chain of its wrappers to
//! rewrite a `ProcessSpec` before the backend starts it. Wrappers registered
//! here form one wrapper of that chain, [`LuaWrappers`], which holds the
//! scripts' wrappers by priority. It is always in the chain, empty until a
//! script registers one, so a wrapper registered after a hook or an MCP
//! server was set up still reaches it.
//!
//! A wrapper that fails stops the process from starting: a sandbox that
//! cannot be applied must not be skipped.

use super::authority::Caller;
use super::fail;
use crate::script::actor::ActorLink;
use mlua::{Function, Lua, MultiValue, RegistryKey, Table, Value, WeakLua};
use rb_lua::actor::Callback;
use rb_lua::attribution::{Owner, Root};
use rb_lua::doc::{FnDoc, Phase, VmKind, bind};
use rb_schema::plugin::GrantKind;
use rb_tools::exec::{ExecError, ExecPurpose, ExecWrapper, ProcessSpec};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// How long a function wrapper may run.
const WRAPPER_BUDGET: Duration = Duration::from_millis(100);
/// How long a thread that is not the VM's waits for a function wrapper to
/// run, queue time included. The VM's callbacks are short and interleave, so
/// a wrapper waits for a few of them at most. Past it the process does not
/// start, which beats pinning a worker for as long as a stuck VM holds the
/// lock.
const WRAPPER_WAIT: Duration = Duration::from_secs(1);
const DEFAULT_PRIORITY: i64 = 50;

const PURPOSES: [&str; 5] = ["tool", "hook", "monitor", "mcp", "helper"];

fn purpose_word(purpose: &ExecPurpose) -> &'static str {
    match purpose {
        ExecPurpose::Tool { .. } => "tool",
        ExecPurpose::Hook => "hook",
        ExecPurpose::Monitor => "monitor",
        ExecPurpose::McpServer => "mcp",
        ExecPurpose::Helper => "helper",
    }
}

enum Kind {
    /// A table: an argv prefix, variables to set and to remove.
    Data {
        prefix: Vec<String>,
        env: BTreeMap<String, String>,
        env_remove: Vec<String>,
    },
    Function(RegistryKey),
}

struct Entry {
    name: String,
    owner: Owner,
    priority: i64,
    seq: u64,
    /// `None`: every purpose.
    purposes: Option<Vec<String>>,
    kind: Kind,
}

/// The registry of one VM and the wrapper that puts it in a session's chain.
pub struct ExecApi {
    entries: Mutex<Vec<Entry>>,
    next: AtomicU64,
    frozen: AtomicBool,
    lua: WeakLua,
    actor: Option<ActorLink>,
    /// The registry of the VM that took this one's place when it died
    /// (`LuaHost::hand_over`). An `Exec` that outlives the VM, such as a
    /// stdio MCP server's, keeps this registry's wrapper, which follows the
    /// handover instead of failing for good.
    successor: Mutex<Option<Arc<ExecApi>>>,
}

impl ExecApi {
    pub fn new(lua: &Lua) -> Arc<Self> {
        Arc::new(Self {
            entries: Mutex::new(Vec::new()),
            next: AtomicU64::new(0),
            frozen: AtomicBool::new(false),
            lua: lua.weak(),
            actor: ActorLink::of(lua),
            successor: Mutex::new(None),
        })
    }

    /// `next` serves the processes this registry's VM served, now it is dead.
    pub fn hand_over(&self, next: Arc<ExecApi>) {
        *self.successor.lock().unwrap_or_else(|e| e.into_inner()) = Some(next);
    }

    /// The registry to ask: the last one of the chain of successors whose
    /// predecessor is dead, or this one.
    fn live(self: &Arc<Self>) -> Arc<ExecApi> {
        let mut api = self.clone();
        loop {
            if !api.actor.as_ref().is_some_and(ActorLink::is_dead) {
                return api;
            }
            let next = api
                .successor
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            match next {
                Some(next) => api = next,
                None => return api,
            }
        }
    }

    /// Refuse every registration from now on.
    pub fn freeze(&self) {
        self.frozen.store(true, Ordering::SeqCst);
    }

    /// The wrapper to put in a session's `Exec`: it applies what scripts
    /// registered, whenever it is called.
    pub fn wrapper(self: &Arc<Self>) -> Arc<dyn ExecWrapper> {
        Arc::new(LuaWrappers(self.clone()))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<Entry>> {
        self.entries.lock().unwrap_or_else(|e| e.into_inner())
    }
}

struct LuaWrappers(Arc<ExecApi>);

impl ExecWrapper for LuaWrappers {
    fn wrap(&self, mut spec: ProcessSpec) -> Result<ProcessSpec, ExecError> {
        let api = &self.0.live();
        // What to apply, in the order of the chain, taken now so no lock is
        // held while Lua runs.
        let plan: Vec<usize> = {
            let entries = api.lock();
            let mut order: Vec<&Entry> = entries
                .iter()
                .filter(|entry| {
                    entry.purposes.as_ref().is_none_or(|purposes| {
                        purposes.iter().any(|p| p == purpose_word(&spec.purpose))
                    })
                })
                .collect();
            order.sort_by_key(|entry| (entry.priority, entry.seq));
            order.iter().map(|entry| entry.seq as usize).collect()
        };
        for seq in plan {
            spec = ExecApi::apply(api, seq as u64, spec)?;
        }
        Ok(spec)
    }
}

impl ExecApi {
    fn apply(this: &Arc<Self>, seq: u64, spec: ProcessSpec) -> Result<ProcessSpec, ExecError> {
        let entries = this.lock();
        let Some(entry) = entries.iter().find(|entry| entry.seq == seq) else {
            return Ok(spec);
        };
        match &entry.kind {
            Kind::Data {
                prefix,
                env,
                env_remove,
            } => Ok(apply_data(spec, prefix, env, env_remove)),
            Kind::Function(_) => {
                let name = entry.name.clone();
                let root = Root::new(entry.owner.clone(), format!("exec wrapper {name}"));
                drop(entries);
                let fail = |reason: String| {
                    ExecError::Wrap(format!("the exec wrapper {name} failed: {reason}"))
                };
                let Some(actor) = this.actor.clone() else {
                    return this.run_here(seq, root, spec).map_err(fail);
                };
                if actor.is_dead() {
                    return Err(fail("the Lua VM stopped responding".to_string()));
                }
                // The VM's own thread holds its lock or can take it again, so
                // it runs the wrapper in place. Any other thread would block
                // on that lock for as long as a callback stuck in native code
                // keeps it, so it hands the call to the VM and waits a while.
                if actor.on_actor_thread() {
                    this.run_here(seq, root, spec).map_err(fail)
                } else {
                    this.run_on_actor(&actor, seq, root, spec).map_err(fail)
                }
            }
        }
    }

    /// The wrapper function of entry `seq`.
    fn function(&self, lua: &Lua, seq: u64) -> mlua::Result<Function> {
        let entries = self.lock();
        match entries
            .iter()
            .find(|entry| entry.seq == seq)
            .map(|e| &e.kind)
        {
            Some(Kind::Function(key)) => lua.registry_value(key),
            _ => Err(fail("exec wrapper", "the wrapper was removed")),
        }
    }

    /// Run the wrapper on this thread, taking the VM's lock.
    fn run_here(&self, seq: u64, root: Root, spec: ProcessSpec) -> Result<ProcessSpec, String> {
        let lua = self
            .lua
            .try_upgrade()
            .ok_or_else(|| "the Lua VM is gone".to_string())?;
        // The VM's lock goes first, then the root: the roots are one stack
        // for the whole VM, and the actor's callbacks read its top. A root
        // pushed before the lock is held would be the owner of whatever the
        // actor runs in between.
        lua.exec_raw_lua(|_| {
            let function = self.function(&lua, seq)?;
            rb_lua::attribution::with_root(&lua, root, || {
                rb_lua::deadline::with_budget(&lua, WRAPPER_BUDGET, EXCEEDED, || {
                    let table = spec_to_table(&lua, &spec)?;
                    let rewritten: Value = function.call(table)?;
                    table_to_spec(rewritten, spec)
                })
            })
        })
        .map_err(|e| super::r#async::plain_message(&e))
    }

    /// Run the wrapper as a callback of the VM and wait for it.
    fn run_on_actor(
        self: &Arc<Self>,
        actor: &ActorLink,
        seq: u64,
        root: Root,
        spec: ProcessSpec,
    ) -> Result<ProcessSpec, String> {
        let (reply, answer) = std::sync::mpsc::channel();
        let token = CancellationToken::new();
        let callback = Callback {
            label: root.label.clone(),
            root,
            session: None,
            user_started: false,
            budget: WRAPPER_BUDGET,
            exceeded: EXCEEDED,
        };
        let api = self.clone();
        let sent = spec.clone();
        actor
            .start(
                callback,
                token.clone(),
                move |lua| {
                    let function = api.function(lua, seq)?;
                    let table = spec_to_table(lua, &sent)?;
                    Ok((function, MultiValue::from_iter([Value::Table(table)])))
                },
                move |_, result| {
                    let outcome = result
                        .and_then(|values| table_to_spec(rb_lua::actor::first(values), spec))
                        .map_err(|e| super::r#async::plain_message(&e));
                    let _ = reply.send(outcome);
                },
            )
            .map_err(|e| e.to_string())?;
        match answer.recv_timeout(WRAPPER_WAIT) {
            Ok(outcome) => outcome,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                token.cancel();
                Err(format!(
                    "the Lua VM did not run it within {} ms",
                    WRAPPER_WAIT.as_millis()
                ))
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                Err("the Lua VM stopped responding".to_string())
            }
        }
    }
}

const EXCEEDED: &str = "the exec wrapper ran past its 100 ms budget";

fn apply_data(
    mut spec: ProcessSpec,
    prefix: &[String],
    env: &BTreeMap<String, String>,
    env_remove: &[String],
) -> ProcessSpec {
    if let Some((first, rest)) = prefix.split_first() {
        let mut args: Vec<OsString> = rest.iter().map(OsString::from).collect();
        args.push(spec.program.clone());
        args.append(&mut spec.args);
        spec.program = OsString::from(first);
        spec.args = args;
    }
    for (name, value) in env {
        spec.env.set(name.as_str(), value.as_str());
    }
    for name in env_remove {
        spec.env.set.remove(&OsString::from(name));
        let name = OsString::from(name);
        if !spec.env.remove.contains(&name) {
            spec.env.remove.push(name);
        }
    }
    spec
}

fn lossy(text: &std::ffi::OsStr) -> String {
    text.to_string_lossy().into_owned()
}

fn spec_to_table(lua: &Lua, spec: &ProcessSpec) -> mlua::Result<Table> {
    let table = lua.create_table()?;
    table.set("program", lossy(&spec.program))?;
    table.set(
        "args",
        spec.args.iter().map(|arg| lossy(arg)).collect::<Vec<_>>(),
    )?;
    table.set("cwd", spec.cwd.to_string_lossy().into_owned())?;
    let env = lua.create_table()?;
    for (name, value) in &spec.env.set {
        env.set(lossy(name), lossy(value))?;
    }
    table.set("env", env)?;
    table.set(
        "env_remove",
        spec.env
            .remove
            .iter()
            .map(|name| lossy(name))
            .collect::<Vec<_>>(),
    )?;
    table.set("purpose", purpose_word(&spec.purpose))?;
    if let ExecPurpose::Tool { name } = &spec.purpose {
        table.set("tool", name.as_str())?;
    }
    Ok(table)
}

fn strings(what: &str, key: &str, value: &Value) -> mlua::Result<Vec<String>> {
    let Value::Table(list) = value else {
        return Err(fail(what, format!("{key} must be a list of strings")));
    };
    let mut out = Vec::new();
    for item in list.sequence_values::<Value>() {
        match item? {
            Value::String(text) => out.push(text.to_str()?.to_string()),
            _ => return Err(fail(what, format!("{key} must be a list of strings"))),
        }
    }
    Ok(out)
}

/// What a wrapper function returned, applied to the spec it was given.
fn table_to_spec(value: Value, mut spec: ProcessSpec) -> mlua::Result<ProcessSpec> {
    let what = "exec wrapper";
    let Value::Table(table) = value else {
        return Err(fail(what, "must return the rewritten spec table"));
    };
    for pair in table.pairs::<Value, Value>() {
        let (key, value) = pair?;
        let Value::String(key) = key else {
            return Err(fail(what, "the spec has a key that is not a name"));
        };
        let key = key.to_str()?.to_string();
        let text = |value: &Value| match value {
            Value::String(text) => Ok(text.to_str()?.to_string()),
            _ => Err(fail(what, format!("{key} must be a string"))),
        };
        match key.as_str() {
            "program" => spec.program = OsString::from(text(&value)?),
            "args" => {
                spec.args = strings(what, &key, &value)?
                    .into_iter()
                    .map(OsString::from)
                    .collect();
            }
            "cwd" => spec.cwd = text(&value)?.into(),
            "env" => {
                let Value::Table(vars) = &value else {
                    return Err(fail(what, "env must be a table of strings"));
                };
                spec.env.set.clear();
                for pair in vars.pairs::<String, Value>() {
                    let (name, value) = pair?;
                    let Value::String(value) = value else {
                        return Err(fail(what, format!("env.{name} must be a string")));
                    };
                    spec.env.set(name, value.to_str()?.to_string());
                }
            }
            "env_remove" => {
                spec.env.remove = strings(what, &key, &value)?
                    .into_iter()
                    .map(OsString::from)
                    .collect();
            }
            // What the wrapper was told about the process, not something it
            // may change.
            "purpose" | "tool" => {}
            other => {
                return Err(fail(
                    what,
                    format!("unknown key {other:?} (known: program, args, cwd, env, env_remove)"),
                ));
            }
        }
    }
    Ok(spec)
}

fn data_wrapper(table: &Table) -> mlua::Result<Kind> {
    let what = "rb.exec.register_wrapper";
    let mut prefix = Vec::new();
    let mut env = BTreeMap::new();
    let mut env_remove = Vec::new();
    for pair in table.pairs::<Value, Value>() {
        let (key, value) = pair?;
        let Value::String(key) = key else {
            return Err(fail(what, "the wrapper has a key that is not a name"));
        };
        let key = key.to_str()?.to_string();
        match key.as_str() {
            "prefix" => prefix = strings(what, &key, &value)?,
            "env_remove" => env_remove = strings(what, &key, &value)?,
            "env" => {
                let Value::Table(vars) = &value else {
                    return Err(fail(what, "env must be a table of strings"));
                };
                for pair in vars.pairs::<String, Value>() {
                    let (name, value) = pair?;
                    let Value::String(value) = value else {
                        return Err(fail(what, format!("env.{name} must be a string")));
                    };
                    env.insert(name, value.to_str()?.to_string());
                }
            }
            other => {
                return Err(fail(
                    what,
                    format!("unknown key {other:?} (known: prefix, env, env_remove)"),
                ));
            }
        }
    }
    Ok(Kind::Data {
        prefix,
        env,
        env_remove,
    })
}

fn valid_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'.' | b'-')
        })
}

pub fn install(lua: &Lua, api: Arc<ExecApi>) -> mlua::Result<()> {
    let ns = super::child_table(&rb_lua::rb_table(lua)?, lua, "exec")?;
    let registry = api.clone();
    bind(
        lua,
        &ns,
        FnDoc::sig(
            "rb.exec.register_wrapper",
            "fun(name: string, wrapper: fun(spec: table): table | { prefix: string[]?, env: table<string, string>?, env_remove: string[]? }, opts: { purposes: string[]?, priority: integer? }?)",
            "Add a wrapper to the chain every process of the session passes through. A table is a prefix put in front of the program and its arguments, variables to set and variables to remove. A function gets `{ program, args, cwd, env, env_remove, purpose, tool }` and returns the rewritten table, within 100 ms and without waiting. `purposes` limits it to some of `tool`, `hook`, `monitor`, `mcp` and `helper`. Wrappers apply by ascending `priority` (default 50), so the highest is outermost. A wrapper that fails stops the process from starting. A plugin needs the `exec_wrap` grant.",
        )
        .phase(Phase::Reg)
        .grant("exec_wrap")
        .vms(&[VmKind::Session]),
        move |lua, (name, wrapper, opts): (String, Value, Option<Table>)| {
            let what = "rb.exec.register_wrapper";
            let caller = Caller::registering(lua, what)?;
            if registry.frozen.load(Ordering::SeqCst) {
                return Err(fail(what, "registry frozen: use /reload"));
            }
            if !valid_name(&name) {
                return Err(fail(what, "a name is 1 to 64 characters of a-z, 0-9, _, . and -"));
            }
            if let Some(plugin) = caller.lacking(lua, GrantKind::ExecWrap, None) {
                return Err(fail(
                    what,
                    format!("plugin {plugin} needs the exec_wrap grant to add an exec wrapper"),
                ));
            }
            let mut purposes: Option<Vec<String>> = None;
            let mut priority = DEFAULT_PRIORITY;
            for (key, value) in super::options(what, opts, &["purposes", "priority"])? {
                match key.as_str() {
                    "purposes" => {
                        let list = strings(what, &key, &value)?;
                        if let Some(bad) = list.iter().find(|p| !PURPOSES.contains(&p.as_str())) {
                            return Err(fail(
                                what,
                                format!("purpose {bad:?} is not one of {}", PURPOSES.join(", ")),
                            ));
                        }
                        purposes = Some(list);
                    }
                    _ => match value {
                        Value::Integer(n) => priority = n,
                        _ => return Err(fail(what, "priority must be an integer")),
                    },
                }
            }
            let kind = match wrapper {
                Value::Function(function) => Kind::Function(lua.create_registry_value(function)?),
                Value::Table(table) => data_wrapper(&table)?,
                _ => return Err(fail(what, "the wrapper must be a function or a table")),
            };
            let owner = match caller.owner() {
                Owner::Host => Owner::User,
                other => other.clone(),
            };
            let mut entries = registry.lock();
            if let Some(held) = entries.iter().find(|entry| entry.name == name) {
                return Err(fail(
                    what,
                    format!("wrapper {name} is already registered by {}", held.owner.key()),
                ));
            }
            entries.push(Entry {
                name,
                owner,
                priority,
                seq: registry.next.fetch_add(1, Ordering::SeqCst),
                purposes,
                kind,
            });
            Ok(())
        },
    )?;

    bind(
        lua,
        &ns,
        FnDoc::sig(
            "rb.exec.list_wrappers",
            "fun(): { name: string, owner: string, priority: integer }[]",
            "The wrappers in the order they apply.",
        )
        .vms(&[VmKind::Session]),
        move |lua, ()| {
            let entries = api.lock();
            let mut rows: Vec<&Entry> = entries.iter().collect();
            rows.sort_by_key(|entry| (entry.priority, entry.seq));
            let out = lua.create_table()?;
            for (index, entry) in rows.into_iter().enumerate() {
                let row = lua.create_table()?;
                row.set("name", entry.name.as_str())?;
                row.set("owner", entry.owner.key())?;
                row.set("priority", entry.priority)?;
                out.set(index + 1, row)?;
            }
            Ok(out)
        },
    )?;
    Ok(())
}
