//! Script environments (plugins 7.2, 6.3, 2.5).
//!
//! Each plugin gets one environment table per VM. Its entry scripts and every
//! module file that runs in it use the table as `_ENV`. The environment holds
//! the reduced library, its own `require` and `load`, wrapped `pcall` and
//! `coroutine`, and a read-only `rb` view. The user's and the project's files
//! get an environment with the full standard library. No environment holds
//! the real globals table, and `_G.rb` is `nil` in every one.
//!
//! The reduced library: `assert`, `error`, `ipairs`, `next`, `pairs`,
//! `pcall`, `xpcall`, `print` (to `rb.log.info`), `rawequal`, `rawget`,
//! `rawset`, `rawlen`, `select`, `setmetatable`, `getmetatable`, `tonumber`,
//! `tostring`, `type`, and copies of `string` (without `string.dump`),
//! `table`, `math`, `utf8`, `os.time`, `os.clock` and `os.date`. `coroutine`,
//! `load` and `require` are wrapped. `io`, `debug`, `package`, `dofile`,
//! `loadfile`, `collectgarbage` and every other `os` function are absent.
//!
//! The environment's Lua half is `env.lua`.

use crate::attribution::{self, BOOTSTRAP_CHUNK, Owner, Root, chunk};
use crate::deadline;
use crate::runtime_path::{self, Found};
use crate::shared::{EnvRecord, Shared, lock};
use mlua::{Function, Lua, MultiValue, Table, Thread, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const BOOTSTRAP: &str = include_str!("env.lua");

/// The names the stock `require` returns from `package.loaded`. `require("_G")`
/// would hand a plugin the real globals table.
const STANDARD_NAMES: [&str; 10] = [
    "_G",
    "io",
    "os",
    "debug",
    "package",
    "coroutine",
    "string",
    "table",
    "math",
    "utf8",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Library {
    /// The reduced library of a plugin.
    Reduced,
    /// The whole standard library: the user's and the project's own code.
    Full,
}

#[derive(Clone, Debug)]
pub struct EnvSpec {
    pub owner: Owner,
    /// The start of the chunk name of every file that runs here, with its
    /// separator: `bundled:git/`, `user:`.
    pub prefix: String,
    pub library: Library,
    /// Top-level `rb` namespaces the view does not show: the ones the plugin
    /// did not declare (plugins 6.3).
    pub hidden: Vec<String>,
}

impl EnvSpec {
    fn plugin(name: &str, prefix: String) -> Self {
        Self {
            owner: Owner::Plugin(name.to_string()),
            prefix,
            library: Library::Reduced,
            hidden: Vec::new(),
        }
    }

    pub fn bundled(name: &str) -> Self {
        Self::plugin(name, chunk::bundled(name, ""))
    }

    pub fn installed(name: &str, rev: &str) -> Self {
        Self::plugin(name, chunk::installed(name, rev, ""))
    }

    pub fn session(name: &str) -> Self {
        Self::plugin(name, chunk::session(name, ""))
    }

    pub fn user() -> Self {
        Self {
            owner: Owner::User,
            prefix: chunk::user(""),
            library: Library::Full,
            hidden: Vec::new(),
        }
    }

    pub fn project() -> Self {
        Self {
            owner: Owner::Project,
            prefix: chunk::project(""),
            library: Library::Full,
            hidden: Vec::new(),
        }
    }

    pub fn hide(mut self, namespaces: &[&str]) -> Self {
        self.hidden = namespaces.iter().map(|n| n.to_string()).collect();
        self
    }
}

/// One environment of one VM.
#[derive(Clone)]
pub struct Env {
    record: Arc<EnvRecord>,
    table: Table,
}

impl Env {
    pub fn owner(&self) -> &Owner {
        &self.record.owner
    }

    pub fn prefix(&self) -> &str {
        &self.record.prefix
    }

    /// The table scripts use as `_ENV`.
    pub fn table(&self) -> &Table {
        &self.table
    }

    /// The chunk name of the file at `rel` that runs in this environment.
    pub fn chunk_name(&self, rel: &str) -> String {
        format!("{}{rel}", self.record.prefix)
    }
}

fn root_table(lua: &Lua, shared: &Shared) -> mlua::Result<Table> {
    let mut slot = lock(&shared.thread_roots);
    if let Some(key) = slot.as_ref() {
        return lua.registry_value(key);
    }
    let table = lua.create_table()?;
    let meta = lua.create_table()?;
    meta.set("__mode", "k")?;
    table.set_metatable(Some(meta))?;
    *slot = Some(lua.create_registry_value(table.clone())?);
    Ok(table)
}

fn encode_root(root: &Root) -> String {
    format!("{}\u{1f}{}", root.owner.key(), root.label)
}

fn decode_root(text: &str) -> Root {
    let (owner, label) = text.split_once('\u{1f}').unwrap_or((text, ""));
    Root::new(Owner::from_key(owner), label)
}

/// The helpers `env.lua` calls. They are locals of the bootstrap chunk, so no
/// script can reach them.
fn helpers(lua: &Lua) -> mlua::Result<Table> {
    let h = lua.create_table()?;
    h.set(
        "exceeded",
        lua.create_function(|lua, ()| Ok(deadline::exceeded(lua)))?,
    )?;
    h.set(
        "record",
        lua.create_function(|lua, thread: Thread| {
            let shared = Shared::of(lua)?;
            let root = shared.current_root().unwrap_or_else(|| Root::host("host"));
            root_table(lua, &shared)?.set(thread, encode_root(&root))
        })?,
    )?;
    h.set(
        "enter",
        lua.create_function(|lua, thread: Thread| {
            let shared = Shared::of(lua)?;
            let recorded = root_table(lua, &shared)?.get::<Option<String>>(thread)?;
            let root = match recorded {
                Some(text) => decode_root(&text),
                None => shared.current_root().unwrap_or_else(|| Root::host("host")),
            };
            Ok(shared.push_root(root))
        })?,
    )?;
    h.set(
        "restore",
        lua.create_function(|lua, depth: usize| {
            Shared::of(lua)?.truncate_roots(depth);
            Ok(())
        })?,
    )?;
    h.set(
        "message",
        lua.create_function(|lua, value: Value| match value {
            Value::Error(error) => Ok(Value::String(lua.create_string(plain_message(&error))?)),
            other => Ok(other),
        })?,
    )?;
    h.set(
        "log",
        lua.create_function(|_, (owner, message): (String, String)| {
            crate::base::emit(
                crate::base::Level::Info,
                &Owner::from_key(&owner),
                &message,
                "",
            );
            Ok(())
        })?,
    )?;
    Ok(h)
}

/// The text of an error a binding raised, without the traceback mlua adds
/// and without the `runtime error:` prefix of its own display.
pub fn plain_message(error: &mlua::Error) -> String {
    match error {
        mlua::Error::RuntimeError(message) => message.clone(),
        mlua::Error::CallbackError { cause, .. } => plain_message(cause),
        mlua::Error::WithContext { cause, .. } => plain_message(cause),
        other => other.to_string(),
    }
}

/// Load the bootstrap once: it locks the string metatable, makes the global
/// `pcall` and `xpcall` keep a passed deadline passed, and returns the
/// constructor of environments.
pub(crate) fn bootstrap(lua: &Lua) -> mlua::Result<Table> {
    let shared = Shared::of(lua)?;
    if let Some(key) = lock(&shared.bootstrap).as_ref() {
        return lua.registry_value(key);
    }
    let table: Table = lua
        .load(BOOTSTRAP)
        .set_name(BOOTSTRAP_CHUNK)
        .call(helpers(lua)?)?;
    let globals = lua.globals();
    globals.set("pcall", table.get::<Function>("pcall")?)?;
    globals.set("xpcall", table.get::<Function>("xpcall")?)?;
    *lock(&shared.bootstrap) = Some(lua.create_registry_value(table.clone())?);
    Ok(table)
}

/// Make the environment `spec` describes, and remember it as the environment
/// of its owner: a plugin's module roots run their files in it.
pub fn new_env(lua: &Lua, spec: EnvSpec) -> mlua::Result<Env> {
    let shared = Shared::of(lua)?;
    let boot = bootstrap(lua)?;
    let table = lua.create_table()?;
    let record = Arc::new(EnvRecord {
        owner: spec.owner.clone(),
        prefix: spec.prefix.clone(),
        table: lua.create_registry_value(table.clone())?,
        own: lua.create_registry_value(lua.create_table()?)?,
        seen: lua.create_registry_value(lua.create_table()?)?,
        files: Mutex::new(BTreeMap::new()),
        loading: Mutex::new(BTreeSet::new()),
        full: spec.library == Library::Full,
    });
    lock(&shared.envs).insert(spec.owner.clone(), record.clone());

    let require_record = record.clone();
    let require =
        lua.create_function(move |lua, name: String| require(lua, &require_record, name))?;
    let hidden = lua.create_table()?;
    for name in &spec.hidden {
        hidden.set(name.as_str(), true)?;
    }
    let arguments = lua.create_table()?;
    arguments.set("env", table.clone())?;
    arguments.set("full", spec.library == Library::Full)?;
    arguments.set("prefix", spec.prefix.as_str())?;
    arguments.set("owner", spec.owner.key())?;
    arguments.set("require", require)?;
    arguments.set("rb", crate::vm::rb_table(lua)?)?;
    arguments.set("hidden", hidden)?;
    boot.get::<Function>("build")?.call::<Table>(arguments)?;
    Ok(Env { record, table })
}

/// The environment made for `owner`, if any.
pub fn env_of(lua: &Lua, owner: &Owner) -> mlua::Result<Option<Env>> {
    let shared = Shared::of(lua)?;
    let Some(record) = lock(&shared.envs).get(owner).cloned() else {
        return Ok(None);
    };
    let table = lua.registry_value(&record.table)?;
    Ok(Some(Env { record, table }))
}

/// Run `source` in `env` as the file at `rel`, under the deadline, with the
/// environment's owner as the root.
pub fn run_chunk_in(
    lua: &Lua,
    env: &Env,
    rel: &str,
    source: &str,
    budget: Duration,
) -> mlua::Result<()> {
    let name = env.chunk_name(rel);
    let root = Root::new(env.owner().clone(), name.clone());
    attribution::with_root(lua, root, || {
        deadline::with_budget(lua, budget, "script budget exceeded", || {
            lua.load(source)
                .set_name(name)
                .set_environment(env.table.clone())
                .exec()
        })
    })
}

fn error(message: String) -> mlua::Error {
    mlua::Error::RuntimeError(message)
}

fn require(lua: &Lua, requester: &Arc<EnvRecord>, name: String) -> mlua::Result<Value> {
    let seen: Table = lua.registry_value(&requester.seen)?;
    let hit: Value = seen.get(name.as_str())?;
    if !matches!(hit, Value::Nil) {
        return Ok(hit);
    }
    if STANDARD_NAMES.contains(&name.as_str()) {
        if !requester.full {
            return Err(error(format!("require: {name} is not a module here")));
        }
        let package: Table = lua.globals().get("package")?;
        let loaded: Table = package.get("loaded")?;
        return loaded.get(name.as_str());
    }
    let shared = Shared::of(lua)?;
    let roots = lock(&shared.module_roots).clone();
    let found = runtime_path::resolve(&roots, &name).map_err(|e| error(format!("require: {e}")))?;
    if found.is_none()
        && let Some(message) = crate::lazy::gone(&name)
    {
        return Err(error(format!("require: {message}")));
    }
    let value = match found {
        Some(found) => {
            let runner = match &roots[found.index].plugin {
                Some(plugin) => lock(&shared.envs)
                    .get(&Owner::Plugin(plugin.clone()))
                    .cloned()
                    .ok_or_else(|| {
                        error(format!(
                            "require: module {name:?} belongs to plugin {plugin}, which has no environment"
                        ))
                    })?,
                None => requester.clone(),
            };
            let value = load_in(
                lua,
                &runner,
                &name,
                &found,
                roots[found.index].plugin.is_some(),
            )?;
            hand_out(lua, requester, &runner, value)?
        }
        None => preloaded(lua, &name)?,
    };
    seen.set(name.as_str(), value.clone())?;
    Ok(value)
}

/// `require(name)` as code of `owner`'s environment calls it. `None` when
/// the owner has no environment: its code runs in the globals and uses the
/// global `require`.
pub(crate) fn require_as(lua: &Lua, owner: &Owner, name: &str) -> mlua::Result<Option<Value>> {
    let Some(record) = lock(&Shared::of(lua)?.envs).get(owner).cloned() else {
        return Ok(None);
    };
    require(lua, &record, name.to_string()).map(Some)
}

/// The module `name` of `plugin`'s root as the plugin's environment holds it:
/// run there once and cached there. The stock `require` of the user's and
/// the project's files takes it from here, so a module a plugin loaded is
/// the same table for them and does not run a second time. `None` when the
/// plugin has no environment.
pub(crate) fn owned_module(
    lua: &Lua,
    plugin: &str,
    name: &str,
    found: &Found,
) -> mlua::Result<Option<Value>> {
    let shared = Shared::of(lua)?;
    let Some(runner) = lock(&shared.envs)
        .get(&Owner::Plugin(plugin.to_string()))
        .cloned()
    else {
        return Ok(None);
    };
    load_in(lua, &runner, name, found, true).map(Some)
}

/// A module table handed to a plugin other than its owner is a read-only
/// proxy. Nested tables are not wrapped (plugins 6.6).
fn hand_out(
    lua: &Lua,
    requester: &Arc<EnvRecord>,
    runner: &Arc<EnvRecord>,
    value: Value,
) -> mlua::Result<Value> {
    if !requester.owner.is_plugin() || requester.owner == runner.owner {
        return Ok(value);
    }
    let Value::Table(_) = value else {
        return Ok(value);
    };
    let boot = bootstrap(lua)?;
    boot.get::<Function>("module_view")?.call(value)
}

/// Run a module file once in `runner` and cache what it returns.
fn load_in(
    lua: &Lua,
    runner: &Arc<EnvRecord>,
    name: &str,
    found: &Found,
    plugin_root: bool,
) -> mlua::Result<Value> {
    let own: Table = lua.registry_value(&runner.own)?;
    let cached: Value = own.get(name)?;
    if !matches!(cached, Value::Nil) {
        return Ok(cached);
    }
    if !lock(&runner.loading).insert(name.to_string()) {
        return Err(error(format!(
            "require: loop or previous error loading module '{name}'"
        )));
    }
    let outcome = run_module(lua, runner, name, found, plugin_root);
    lock(&runner.loading).remove(name);
    let value = outcome?;
    own.set(name, value.clone())?;
    lock(&runner.files).insert(name.to_string(), found_label(runner, found));
    Ok(value)
}

/// Where `found` is, for a message: its path on disk, or its chunk name for
/// a file embedded in the binary.
fn found_label(runner: &EnvRecord, found: &Found) -> String {
    match found.source {
        runtime_path::Source::Text(_) => format!("{}{}", runner.prefix, found.rel),
        _ => found.display(),
    }
}

/// The modules that ran in `owner`'s environment, with where each came
/// from. Empty when it has no environment.
pub fn modules_of(lua: &Lua, owner: &Owner) -> mlua::Result<Vec<(String, String)>> {
    let shared = Shared::of(lua)?;
    let Some(record) = lock(&shared.envs).get(owner).cloned() else {
        return Ok(Vec::new());
    };
    let files = lock(&record.files);
    Ok(files
        .iter()
        .map(|(name, file)| (name.clone(), file.clone()))
        .collect())
}

fn run_module(
    lua: &Lua,
    runner: &Arc<EnvRecord>,
    name: &str,
    found: &Found,
    plugin_root: bool,
) -> mlua::Result<Value> {
    let source = found.read().map_err(error)?;
    // A plugin's file is named by its path under the plugin. A file of the
    // user's or project's module root is named by its full path, under the
    // prefix of the environment it runs in.
    let rel = if plugin_root {
        found.rel.clone()
    } else {
        found.display()
    };
    let chunk_name = format!("{}{rel}", runner.prefix);
    let env: Table = lua.registry_value(&runner.table)?;
    let function = lua
        .load(&source)
        .set_name(chunk_name)
        .set_environment(env)
        .into_function()?;
    let value: Value = function.call((name, found.display()))?;
    Ok(match value {
        Value::Nil => Value::Boolean(true),
        other => other,
    })
}

/// A module the host registered with `package.preload`: it runs once, in the
/// host's own environment, and its value is shared.
fn preloaded(lua: &Lua, name: &str) -> mlua::Result<Value> {
    let package: Table = lua.globals().get("package")?;
    let loaded: Table = package.get("loaded")?;
    let existing: Value = loaded.get(name)?;
    if !matches!(existing, Value::Nil) {
        return Ok(existing);
    }
    let preload: Table = package.get("preload")?;
    let Value::Function(loader) = preload.get::<Value>(name)? else {
        return Err(error(format!(
            "require: module '{name}' not found on the runtime path"
        )));
    };
    let value: MultiValue = loader.call((name, ":preload:"))?;
    let value = match value.into_iter().next() {
        None | Some(Value::Nil) => Value::Boolean(true),
        Some(other) => other,
    };
    loaded.set(name, value.clone())?;
    Ok(value)
}
