//! `rb.test` (`lua-api.md` 20, `plugins.md` 13): the API plugin specs drive a
//! session with.
//!
//! A spec runs in a VM of its own ([`rb_lua::spec::SpecVm`]) and never inside
//! the plugin under test. `rb.test.session` builds an engine with a scripted
//! provider and a temp workspace, loads the plugin under test as a plugin of
//! the session (with the bundled plugins it depends on) and returns a handle
//! whose methods run turns, fire events and read what the engine did.
//!
//! The fakes (`rb.test.process`, `rb.test.http`, `rb.test.env`) reach every
//! engine a test builds. Each test starts clean: when it ends its sessions
//! close and its fakes go.
//!
//! This module is always compiled, so `rustbucket plugin test` and the cargo tests
//! of the plugins run the same code. Only a spec VM gets the API.

mod fakes;
mod provider;
mod session;

use crate::plugins::Candidate;
use anyhow::Result;
use fakes::{EnvTable, HttpServers, ProcessTable, SpecCallbacks};
use mlua::{IntoLua, Lua, Table, Value as LuaValue};
use rb_lua::actor::waiting_function;
use rb_lua::spec::{SpecHost, SpecVm, run_file};
use rb_lua::{json, mlua};
use serde_json::Value;
use session::{Approve, ChildSpec, TestSession, safe_join};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

pub use rb_lua::spec::{CaseReport, FileReport, Outcome, Report, spec_files};

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// What to run.
pub struct SpecRun<'a> {
    /// The plugin under test: a directory with a `plugin.json` and `tests/`.
    pub plugin_dir: &'a Path,
    /// The bundled plugins the engine is built with: what the plugin under
    /// test may depend on.
    pub bundled: Vec<Candidate>,
    /// A directory the run may fill with sessions, workspaces and fixtures.
    /// The caller removes it.
    pub scratch: &'a Path,
    /// Only the tests whose file or name contains this text.
    pub filter: Option<&'a str>,
}

/// Run every `tests/*_spec.lua` of the plugin, each file on a VM of its own.
/// The engines run on the caller's runtime, which must be a multi-threaded
/// one.
pub async fn run_plugin_specs(run: SpecRun<'_>) -> Report {
    let plugin_dir = match std::fs::canonicalize(run.plugin_dir) {
        Ok(dir) => dir,
        Err(e) => {
            return Report {
                files: vec![FileReport {
                    file: run.plugin_dir.to_string_lossy().to_string(),
                    error: Some(format!("no such plugin directory: {e}")),
                    cases: Vec::new(),
                }],
            };
        }
    };
    let mut report = Report::default();
    for (index, path) in spec_files(&plugin_dir, false).iter().enumerate() {
        let display = display_path(path, run.plugin_dir);
        let harness_dir = run.scratch.join(format!("f{index}"));
        let setup = |vm: &SpecVm| -> mlua::Result<HarnessHost> {
            let harness = Harness::new(
                &plugin_dir,
                run.bundled.clone(),
                harness_dir,
                crate::script::actor::ActorLink::install(vm.lua(), vm.link()),
                tokio::runtime::Handle::current(),
            );
            install(vm, &harness)?;
            Ok(HarnessHost(harness))
        };
        report
            .files
            .push(run_file(path, &display, run.filter, setup).await);
    }
    report
}

/// The path of a spec as the user named the plugin, so a failure line can be
/// opened as printed.
fn display_path(path: &Path, plugin_dir: &Path) -> String {
    match path.file_name() {
        Some(name) => plugin_dir
            .join("tests")
            .join(name)
            .to_string_lossy()
            .to_string(),
        None => path.to_string_lossy().to_string(),
    }
}

/// The fakes of one spec file.
pub struct Fakes {
    pub callbacks: Arc<SpecCallbacks>,
    pub processes: Arc<ProcessTable>,
    pub env: Arc<EnvTable>,
    pub http: HttpServers,
}

/// What one spec file's `rb.test` stands on.
pub struct Harness {
    pub(crate) plugin_dir: PathBuf,
    pub(crate) bundled: Vec<Candidate>,
    scratch: PathBuf,
    runtime: tokio::runtime::Handle,
    fakes: Fakes,
    sessions: Mutex<BTreeMap<u64, Arc<TestSession>>>,
    next: AtomicU64,
    /// The test's workspace, made when something first needs it.
    workspace: Mutex<Option<PathBuf>>,
    tests: AtomicU64,
}

impl Harness {
    fn new(
        plugin_dir: &Path,
        bundled: Vec<Candidate>,
        scratch: PathBuf,
        actor: crate::script::actor::ActorLink,
        runtime: tokio::runtime::Handle,
    ) -> Arc<Self> {
        Arc::new(Self {
            plugin_dir: plugin_dir.to_path_buf(),
            bundled,
            scratch,
            runtime,
            fakes: Fakes {
                callbacks: SpecCallbacks::new(actor),
                processes: Arc::new(ProcessTable::default()),
                env: Arc::new(EnvTable::default()),
                http: HttpServers::default(),
            },
            sessions: Mutex::new(BTreeMap::new()),
            next: AtomicU64::new(1),
            workspace: Mutex::new(None),
            tests: AtomicU64::new(0),
        })
    }

    /// The directory of the running test: its workspace and its sessions'
    /// files.
    fn test_dir(&self) -> PathBuf {
        self.scratch
            .join(format!("t{}", self.tests.load(Ordering::SeqCst)))
    }

    fn workspace(&self) -> Result<PathBuf> {
        let mut slot = lock(&self.workspace);
        if let Some(dir) = slot.as_ref() {
            return Ok(dir.clone());
        }
        let dir = self.test_dir().join("ws");
        std::fs::create_dir_all(&dir)?;
        *slot = Some(dir.clone());
        Ok(dir)
    }

    fn session(&self, table: &Table) -> mlua::Result<Arc<TestSession>> {
        let handle: u64 = table.get("_handle")?;
        lock(&self.sessions).get(&handle).cloned().ok_or_else(|| {
            mlua::Error::RuntimeError(
                "this session belongs to a test that is over: open it inside the test".to_string(),
            )
        })
    }

    /// Run `future` on the caller's runtime, whatever runtime polls this.
    fn on_runtime<T, F>(
        &self,
        future: F,
    ) -> impl std::future::Future<Output = Result<T, String>> + Send + 'static + use<T, F>
    where
        T: Send + 'static,
        F: std::future::Future<Output = Result<T, String>> + Send + 'static,
    {
        let task = self.runtime.spawn(future);
        async move {
            task.await
                .map_err(|e| format!("the test API task failed: {e}"))?
        }
    }
}

/// The host of one spec file: cleans up after each of its tests.
struct HarnessHost(Arc<Harness>);

impl SpecHost for HarnessHost {
    fn after_case(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        let this = &self.0;
        Box::pin(async move {
            let sessions: Vec<Arc<TestSession>> = {
                let mut sessions = lock(&this.sessions);
                std::mem::take(&mut *sessions).into_values().collect()
            };
            for session in sessions {
                let _ = session.close().await;
            }
            this.fakes.http.stop();
            this.fakes.processes.clear();
            this.fakes.env.clear();
            this.fakes.callbacks.clear();
            *lock(&this.workspace) = None;
            this.tests.fetch_add(1, Ordering::SeqCst);
        })
    }
}

/// The options of `rb.test.session`.
#[derive(Debug, Default)]
pub struct SessionOpts {
    pub agent: Option<String>,
    pub files: BTreeMap<String, String>,
    pub git: bool,
    pub mode: Option<String>,
    /// Unlock the launch-only modes, as `--dangerous` does, without
    /// starting in one.
    pub dangerous: bool,
    pub plugins: Vec<String>,
    pub opts: BTreeMap<String, Value>,
    pub trust: bool,
    pub plugin_dirs: Vec<String>,
    /// The date, `YYYY-MM-DD`, `context.inject` handlers are told.
    pub date: Option<String>,
    /// What the model accepts of notes in the conversation.
    pub model_caps: Option<rb_providers::ModelCaps>,
    /// A spec, as Lua data, for `rb.plugins.setup` in the user's
    /// `init.lua`.
    pub spec: Option<String>,
    /// Lua the user's `init.lua` runs after the spec.
    pub init: Option<String>,
}

impl SessionOpts {
    fn parse(value: Value) -> Result<Self, String> {
        let map = match value {
            Value::Null => serde_json::Map::new(),
            Value::Object(map) => map,
            _ => return Err("the options must be a table".to_string()),
        };
        let mut out = SessionOpts {
            trust: true,
            ..SessionOpts::default()
        };
        for (key, value) in map {
            match key.as_str() {
                "files" => {
                    let files = value.as_object().ok_or("`files` must map paths to text")?;
                    for (path, text) in files {
                        let text = text
                            .as_str()
                            .ok_or_else(|| format!("`files[{path:?}]` must be a string"))?;
                        out.files.insert(path.clone(), text.to_string());
                    }
                }
                "agent" => {
                    out.agent = Some(
                        value
                            .as_str()
                            .ok_or("`agent` must be a string")?
                            .to_string(),
                    );
                }
                "git" => out.git = value.as_bool().ok_or("`git` must be a boolean")?,
                "mode" => {
                    out.mode = Some(value.as_str().ok_or("`mode` must be a string")?.to_string());
                }
                "trust" => out.trust = value.as_bool().ok_or("`trust` must be a boolean")?,
                "dangerous" => {
                    out.dangerous = value.as_bool().ok_or("`dangerous` must be a boolean")?;
                }
                "plugins" => out.plugins = string_list(&value, "plugins")?,
                "plugin_dirs" => out.plugin_dirs = string_list(&value, "plugin_dirs")?,
                "opts" => {
                    let opts = value
                        .as_object()
                        .ok_or("`opts` must map plugin names to tables")?;
                    for (plugin, table) in opts {
                        if !table.is_object() {
                            return Err(format!("`opts[{plugin:?}]` must be a table"));
                        }
                        out.opts.insert(plugin.clone(), table.clone());
                    }
                }
                "date" => {
                    let date = value.as_str().ok_or("`date` must be a string")?;
                    check_date(date)?;
                    out.date = Some(date.to_string());
                }
                "model_caps" => out.model_caps = Some(parse_caps(&value)?),
                "init" => {
                    out.init = Some(
                        value
                            .as_str()
                            .ok_or("`init` must be Lua source, a string")?
                            .to_string(),
                    );
                }
                "grants" => {
                    return Err(
                        "`grants` is not supported: the engine has nothing for grant approvals \
                         yet"
                        .to_string(),
                    );
                }
                other => {
                    return Err(format!(
                        "unknown option `{other}`. The options are agent, dangerous, date, files, \
                         git, init, mode, model_caps, plugins, plugin_dirs, opts, spec and trust"
                    ));
                }
            }
        }
        Ok(out)
    }
}

impl SessionOpts {
    /// What the user's `init.lua` adds for these options: one spec of the
    /// `plugins` (turned on) and `opts` entries, then the `spec`'s entries,
    /// which win; then the `init` source.
    pub(crate) fn init_lua(&self) -> String {
        use rb_script::config::lua_value::lua_source;
        let mut entries: BTreeMap<&str, Vec<String>> = BTreeMap::new();
        // The runtime is set through `rb.opt`; no spec names it.
        let mut out = String::new();
        for name in &self.plugins {
            match rb_lua::config_runtime::component(name) {
                Some(component) => {
                    out.push_str(&format!("rb.opt.{}.enabled = true\n", component.path))
                }
                None => entries
                    .entry(name)
                    .or_default()
                    .push("enabled = true".to_string()),
            }
        }
        for (name, opts) in &self.opts {
            match rb_lua::config_runtime::component(name) {
                Some(component) => {
                    out.push_str(&rb_lua::config_runtime::opt_source(component, opts))
                }
                None => entries
                    .entry(name)
                    .or_default()
                    .push(format!("opts = {}", lua_source(opts))),
            }
        }
        if !entries.is_empty() || self.spec.is_some() {
            out.push_str("local spec = {\n");
            for (name, fields) in &entries {
                out.push_str(&format!(
                    "  {{ {}, {} }},\n",
                    lua_source(&Value::String(name.to_string())),
                    fields.join(", ")
                ));
            }
            out.push_str("}\n");
            if let Some(spec) = &self.spec {
                // One entry, or a list of them.
                out.push_str(&format!(
                    "local given = {spec}\n\
                     if type(given) == \"string\" or type(given[1]) == \"string\" \
                     or given.import or given.dir then\n  \
                     table.insert(spec, given)\n\
                     else\n  \
                     for _, entry in ipairs(given) do table.insert(spec, entry) end\n\
                     end\n"
                ));
            }
            out.push_str("rb.plugins.setup({ spec = spec })\n");
        }
        if let Some(init) = &self.init {
            out.push_str(init);
            out.push('\n');
        }
        out
    }
}

/// `value` as Lua source. A spec crosses from the spec's VM to the
/// session's as text, so it holds data only: a function goes in `init`.
fn lua_literal(value: &LuaValue, depth: usize) -> Result<String, String> {
    if depth > 32 {
        return Err("nested too deep".to_string());
    }
    Ok(match value {
        LuaValue::Nil => "nil".to_string(),
        LuaValue::Boolean(flag) => flag.to_string(),
        LuaValue::Integer(n) => n.to_string(),
        LuaValue::Number(n) => format!("{n:?}"),
        LuaValue::String(text) => {
            let text = text.to_str().map_err(|e| e.to_string())?;
            let mut out = String::from("\"");
            for c in text.chars() {
                match c {
                    '"' => out.push_str("\\\""),
                    '\\' => out.push_str("\\\\"),
                    '\n' => out.push_str("\\n"),
                    c if (c as u32) < 0x20 => out.push_str(&format!("\\{:03}", c as u32)),
                    c => out.push(c),
                }
            }
            out.push('"');
            out
        }
        LuaValue::Table(table) => {
            let mut fields = Vec::new();
            for pair in table.clone().pairs::<LuaValue, LuaValue>() {
                let (key, value) = pair.map_err(|e| e.to_string())?;
                let key = match &key {
                    LuaValue::Integer(_) | LuaValue::String(_) => lua_literal(&key, depth + 1)?,
                    other => return Err(format!("a key is a {}", other.type_name())),
                };
                fields.push(format!("[{key}] = {}", lua_literal(&value, depth + 1)?));
            }
            fields.sort();
            format!("{{ {} }}", fields.join(", "))
        }
        LuaValue::Function(_) => {
            return Err("a spec here holds data; give the code in `init`".to_string());
        }
        other => return Err(format!("a {} has no Lua source", other.type_name())),
    })
}

/// `YYYY-MM-DD`, the shape `context.inject` hooks are told.
fn check_date(date: &str) -> Result<(), String> {
    let bytes = date.as_bytes();
    let shaped = bytes.len() == 10
        && bytes.iter().enumerate().all(|(at, b)| {
            if at == 4 || at == 7 {
                *b == b'-'
            } else {
                b.is_ascii_digit()
            }
        });
    if shaped {
        Ok(())
    } else {
        Err(format!("the date {date:?} is not YYYY-MM-DD"))
    }
}

/// `{ system_messages = boolean, system_clear_at = boolean }`. A model that
/// clears a note takes system messages, so the second without the first is
/// refused.
fn parse_caps(value: &Value) -> Result<rb_providers::ModelCaps, String> {
    let map = value
        .as_object()
        .ok_or("`model_caps` must be a table with system_messages and system_clear_at")?;
    let mut caps = rb_providers::ModelCaps::default();
    for (key, value) in map {
        let flag = value
            .as_bool()
            .ok_or_else(|| format!("`model_caps.{key}` must be a boolean"))?;
        match key.as_str() {
            "system_messages" => caps.system_messages = flag,
            "system_clear_at" => caps.system_clear_at = flag,
            other => {
                return Err(format!(
                    "unknown model capability `{other}`. They are system_messages and \
                     system_clear_at"
                ));
            }
        }
    }
    if caps.system_clear_at && !caps.system_messages {
        return Err("`model_caps.system_clear_at` needs `system_messages`".to_string());
    }
    Ok(caps)
}

fn string_list(value: &Value, what: &str) -> Result<Vec<String>, String> {
    value
        .as_array()
        .ok_or_else(|| format!("`{what}` must be a list of strings"))?
        .iter()
        .map(|item| {
            item.as_str()
                .map(str::to_string)
                .ok_or_else(|| format!("`{what}` must be a list of strings"))
        })
        .collect()
}

/// A JSON value handed to the spec as a Lua value. A `null` is `nil`, so a
/// spec tests an absent field as it tests any other.
struct JsonOut(Value);

impl IntoLua for JsonOut {
    fn into_lua(self, lua: &Lua) -> mlua::Result<LuaValue> {
        json::to_lua_plain(lua, &self.0)
    }
}

/// A list of answers, where a `nil` would leave a hole: `null` is
/// `rb.json.null`.
struct JsonList(Value);

impl IntoLua for JsonList {
    fn into_lua(self, lua: &Lua) -> mlua::Result<LuaValue> {
        json::to_lua(lua, &self.0)
    }
}

fn to_json(value: &LuaValue) -> mlua::Result<Value> {
    json::from_lua(value)
}

fn arg_error(what: &str, message: impl std::fmt::Display) -> mlua::Error {
    mlua::Error::RuntimeError(format!("{what}: {message}"))
}

/// Install `rb.test` on the spec VM.
fn install(vm: &SpecVm, harness: &Arc<Harness>) -> mlua::Result<()> {
    let lua = vm.lua();
    let rb = vm.rb()?;
    let test = lua.create_table()?;
    let guard = |f: mlua::Function| vm.guarded(f);

    // --- sessions ---
    let methods = lua.create_table()?;
    let open = {
        let harness = harness.clone();
        waiting_function(lua, "rb.test.session", move |lua, opts: LuaValue| {
            // A spec entry mixes `[1]` with fields, which JSON cannot hold:
            // it goes to the session's init.lua as Lua.
            let (opts, spec) = match opts {
                LuaValue::Table(table) => {
                    let copy = lua.create_table()?;
                    for pair in table.pairs::<LuaValue, LuaValue>() {
                        let (key, value) = pair?;
                        copy.raw_set(key, value)?;
                    }
                    let spec: LuaValue = copy.raw_get("spec")?;
                    copy.raw_set("spec", LuaValue::Nil)?;
                    let spec = match spec {
                        LuaValue::Nil => None,
                        value => Some(
                            lua_literal(&value, 0)
                                .map_err(|e| arg_error("rb.test.session", format!("spec: {e}")))?,
                        ),
                    };
                    (LuaValue::Table(copy), spec)
                }
                other => (other, None),
            };
            let mut opts =
                SessionOpts::parse(to_json(&opts)?).map_err(|e| arg_error("rb.test.session", e))?;
            opts.spec = spec;
            let task = harness.clone();
            Ok(harness.on_runtime(async move {
                let handle = task.next.fetch_add(1, Ordering::SeqCst);
                let workspace = task.workspace().map_err(|e| e.to_string())?;
                let base = task.test_dir().join(format!("s{handle}"));
                let session = TestSession::open(&base, &workspace, opts, &task, &task.fakes)
                    .await
                    .map_err(|e| format!("rb.test.session: {e:#}"))?;
                let info = serde_json::json!({
                    "_handle": handle,
                    "id": session.id,
                    "workspace": session.workspace.to_string_lossy(),
                });
                lock(&task.sessions).insert(handle, session);
                Ok(JsonOut(info))
            }))
        })?
    };

    // An asynchronous method: the block parses the arguments and returns the
    // future that does the work. A failure of either names the method.
    macro_rules! method {
        ($name:literal, |$s:ident| $body:expr) => {{
            let harness = harness.clone();
            let function = waiting_function(lua, concat!("s:", $name), move |_, this: Table| {
                let $s = harness.session(&this)?;
                let future = $body;
                Ok(harness.clone().on_runtime(async move {
                    future.await.map_err(|e| format!("s:{}: {e:#}", $name))
                }))
            })?;
            methods.set($name, guard(function)?)?;
        }};
        ($name:literal, $args:ty, |$s:ident, $a:ident| $body:expr) => {{
            let harness = harness.clone();
            let function = waiting_function(
                lua,
                concat!("s:", $name),
                move |_, (this, $a): (Table, $args)| {
                    let $s = harness.session(&this)?;
                    let future = $body;
                    Ok(harness.clone().on_runtime(async move {
                        future.await.map_err(|e| format!("s:{}: {e:#}", $name))
                    }))
                },
            )?;
            methods.set($name, guard(function)?)?;
        }};
    }
    // A method that does not wait.
    macro_rules! quick {
        ($name:literal, |$s:ident| $body:expr) => {{
            let harness = harness.clone();
            let function = lua.create_function(move |_, this: Table| {
                let $s = harness.session(&this)?;
                Ok(JsonOut($body))
            })?;
            methods.set($name, guard(function)?)?;
        }};
    }

    method!("turn", (String, LuaValue, Option<Table>), |s, a| {
        let (text, responses, opts) = a;
        let responses =
            provider::parse_responses(&to_json(&responses)?).map_err(|e| arg_error("s:turn", e))?;
        let approve = parse_approve(opts).map_err(|e| arg_error("s:turn", e))?;
        async move { s.turn(&text, responses, &approve).await.map(JsonOut) }
    });
    method!("children", LuaValue, |s, a| {
        let specs = parse_children(&to_json(&a)?).map_err(|e| arg_error("s:children", e))?;
        async move { s.children(specs).await.map(JsonOut) }
    });
    method!("script_child", (String, LuaValue), |s, a| {
        let (task, responses) = a;
        let responses = provider::parse_responses(&to_json(&responses)?)
            .map_err(|e| arg_error("s:script_child", e))?;
        s.script_child(&task, responses);
        async move { anyhow::Ok(JsonOut(Value::Null)) }
    });
    method!("fire", (String, LuaValue), |s, a| {
        let (event, ctx) = a;
        let ctx = to_json(&ctx)?;
        async move { s.fire(&event, ctx).await.map(JsonList) }
    });
    method!("eval", String, |s, a| {
        async move { s.eval(&a).await.map(JsonOut) }
    });
    method!("request", (String, LuaValue), |s, a| {
        let (method, params) = a;
        let params = to_json(&params)?;
        async move { s.request(&method, params).await.map(JsonOut) }
    });
    method!("command", (String, Option<Table>), |s, a| {
        let (line, opts) = a;
        let origin = parse_origin(opts).map_err(|e| arg_error("s:command", e))?;
        async move { s.command(&line, origin).await.map(JsonOut) }
    });
    method!("daemon_fire", (String, LuaValue), |s, a| {
        let (event, ctx) = a;
        let ctx = to_json(&ctx)?;
        async move {
            s.daemon_fire(&event, ctx)
                .await
                .map(|()| JsonOut(Value::Null))
        }
    });
    method!("daemon_eval", String, |s, a| {
        async move { s.daemon_eval(&a).await.map(JsonOut) }
    });
    method!("notes", |s| async move { s.notes().await.map(JsonOut) });
    method!("tools", |s| async move { s.tools().await.map(JsonOut) });
    method!("classifiers", |s| async move {
        s.classifiers().await.map(JsonOut)
    });
    method!("validate_agents", |s| async move {
        s.validate_agents().await.map(JsonOut)
    });
    method!("plugins", |s| async move { s.plugins().await.map(JsonOut) });
    method!("diagnostics", |s| async move {
        s.diagnostics().await.map(JsonOut)
    });
    method!("set_mode", String, |s, a| {
        async move { s.set_mode(&a).await.map(|()| JsonOut(Value::Null)) }
    });
    method!("prompt", Option<String>, |s, a| async move {
        s.prompt(a).await.map(JsonOut)
    });
    method!("set_model", String, |s, a| {
        async move { s.set_model(&a).await.map(|()| JsonOut(Value::Null)) }
    });
    method!("set_effort", String, |s, a| {
        async move { s.set_effort(&a).await.map(|()| JsonOut(Value::Null)) }
    });
    method!("set_date", String, |s, a| {
        check_date(&a).map_err(|e| arg_error("s:set_date", e))?;
        async move {
            s.set_date(&a);
            Ok::<_, anyhow::Error>(JsonOut(Value::Null))
        }
    });
    method!("reload", |s| async move {
        s.reload().await.map(|()| JsonOut(Value::Null))
    });
    method!("close", |s| async move {
        s.close().await.map(|()| JsonOut(Value::Null))
    });
    method!("delete", |s| async move {
        s.delete().await.map(|()| JsonOut(Value::Null))
    });
    {
        let harness = harness.clone();
        let function = lua.create_function(move |_, (this, name): (Table, Option<String>)| {
            let s = harness.session(&this)?;
            Ok(JsonOut(s.emitted(name.as_deref())))
        })?;
        methods.set("emitted", guard(function)?)?;
    }
    quick!("requests", |s| s.requests());
    quick!("patches", |s| s.patches());
    for (name, missing) in [
        ("commands", "the engine has no command registry yet"),
        (
            "entries",
            "the engine has no session entries API (rb.session.append) yet",
        ),
        (
            "advance",
            "the engine has no fake clock or timer API yet: rb.async.sleep waits in real time",
        ),
    ] {
        methods.set(name, unavailable(vm, &format!("s:{name}"), missing)?)?;
    }

    // `rb.test.session(opts)`: the handle table, with the methods behind it.
    let make: mlua::Function = lua
        .load(
            "local open, methods = ...\n\
             return function(opts)\n\
               return setmetatable(open(opts), { __index = methods })\n\
             end",
        )
        .set_name("=rb.test.session")
        .call((open, methods))?;
    test.set("session", guard(make)?)?;

    // --- fakes ---
    let process = lua.create_table()?;
    {
        let harness = harness.clone();
        process.set(
            "fake",
            guard(
                lua.create_function(move |lua, (cmd, handler): (String, mlua::Function)| {
                    let id = harness.fakes.callbacks.register(lua, handler)?;
                    harness.fakes.processes.fake(&cmd, id);
                    Ok(())
                })?,
            )?,
        )?;
    }
    {
        let harness = harness.clone();
        process.set(
            "allow_real",
            guard(lua.create_function(move |_, cmds: Vec<String>| {
                harness.fakes.processes.allow_real(&cmds);
                Ok(())
            })?)?,
        )?;
    }
    let http = lua.create_table()?;
    {
        let harness = harness.clone();
        let serve = waiting_function(lua, "rb.test.http.serve", move |lua, routes: Table| {
            let mut table = BTreeMap::new();
            for pair in routes.pairs::<String, mlua::Function>() {
                let (route, handler) = pair.map_err(|_| {
                    arg_error("rb.test.http.serve", "the routes map paths to functions")
                })?;
                table.insert(route, harness.fakes.callbacks.register(lua, handler)?);
            }
            let task = harness.clone();
            Ok(harness.clone().on_runtime(async move {
                task.fakes
                    .http
                    .serve(table, task.fakes.callbacks.clone())
                    .await
                    .map_err(|e| format!("rb.test.http.serve: {e}"))
            }))
        })?;
        http.set("serve", guard(serve)?)?;
    }
    test.set("http", http)?;

    let fs = lua.create_table()?;
    {
        let harness = harness.clone();
        fs.set(
            "write",
            guard(
                lua.create_function(move |_, (path, data): (String, mlua::LuaString)| {
                    let workspace = harness
                        .workspace()
                        .map_err(|e| arg_error("rb.test.fs.write", e))?;
                    let target = safe_join(&workspace, &path)
                        .map_err(|e| arg_error("rb.test.fs.write", e))?;
                    if let Some(parent) = target.parent() {
                        std::fs::create_dir_all(parent)
                            .map_err(|e| arg_error("rb.test.fs.write", e))?;
                    }
                    std::fs::write(&target, &*data.as_bytes())
                        .map_err(|e| arg_error("rb.test.fs.write", format!("{path}: {e}")))
                })?,
            )?,
        )?;
    }
    {
        let harness = harness.clone();
        fs.set(
            "read",
            guard(lua.create_function(move |lua, path: String| {
                let workspace = harness
                    .workspace()
                    .map_err(|e| arg_error("rb.test.fs.read", e))?;
                let target =
                    safe_join(&workspace, &path).map_err(|e| arg_error("rb.test.fs.read", e))?;
                match std::fs::read(&target) {
                    Ok(bytes) => Ok(Some(lua.create_string(bytes)?)),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
                    Err(e) => Err(arg_error("rb.test.fs.read", format!("{path}: {e}"))),
                }
            })?)?,
        )?;
    }
    test.set("fs", fs)?;

    process.set(
        "path",
        unavailable(
            vm,
            "rb.test.process.path",
            "the engine has no rb.process.which for it to answer yet",
        )?,
    )?;
    test.set("process", process)?;

    let env = lua.create_table()?;
    {
        let harness = harness.clone();
        env.set(
            "set",
            guard(
                lua.create_function(move |_, (name, value): (String, Option<String>)| {
                    harness.fakes.env.set(&name, value);
                    Ok(())
                })?,
            )?,
        )?;
    }
    test.set("env", env)?;

    rb.set("test", test)?;
    Ok(())
}

/// A function of the design that nothing backs yet. It fails with what is
/// missing, so a spec written against `lua-api.md` 20 stops with a reason and
/// not with a call of nil.
fn unavailable(vm: &SpecVm, name: &str, missing: &'static str) -> mlua::Result<mlua::Function> {
    let name = name.to_string();
    vm.guarded(vm.lua().create_function(move |_, _: mlua::MultiValue| {
        Err::<(), _>(mlua::Error::RuntimeError(format!(
            "{name}: not available yet: {missing}"
        )))
    })?)
}

fn parse_children(value: &Value) -> Result<Vec<ChildSpec>, String> {
    let list = value
        .as_array()
        .ok_or("the specs must be a list of { agent, task, responses }")?;
    list.iter()
        .enumerate()
        .map(|(index, spec)| {
            let at = |what: &str| format!("specs[{}]: {what}", index + 1);
            let agent = spec
                .get("agent")
                .and_then(Value::as_str)
                .ok_or_else(|| at("`agent` must be a string"))?;
            let task = spec
                .get("task")
                .and_then(Value::as_str)
                .ok_or_else(|| at("`task` must be a string"))?;
            let responses =
                provider::parse_responses(spec.get("responses").unwrap_or(&Value::Null))
                    .map_err(|e| at(&e))?;
            let output_schema = match spec.get("output_schema") {
                None | Some(Value::Null) => None,
                Some(schema @ Value::Object(_)) => Some(schema.clone()),
                Some(_) => return Err(at("`output_schema` must be a table")),
            };
            Ok(ChildSpec {
                agent: agent.to_string(),
                task: task.to_string(),
                responses,
                output_schema,
            })
        })
        .collect()
}

fn parse_approve(opts: Option<Table>) -> Result<Approve, String> {
    let Some(opts) = opts else {
        return Ok(Approve::All);
    };
    let value: LuaValue = opts.get("approve").map_err(|e| e.to_string())?;
    match value {
        LuaValue::Nil => Ok(Approve::All),
        LuaValue::String(text) => match &*text.to_str().map_err(|e| e.to_string())? {
            "all" => Ok(Approve::All),
            "none" => Ok(Approve::None),
            other => Ok(Approve::Tools(vec![other.to_string()])),
        },
        other => {
            let json = json::from_lua(&other).map_err(|e| e.to_string())?;
            Ok(Approve::Tools(string_list(&json, "approve")?))
        }
    }
}

/// The `origin` option of `s:command`: `tui`, `headless` or `client`.
fn parse_origin(opts: Option<Table>) -> Result<rb_ipc::CommandOrigin, String> {
    use rb_ipc::CommandOrigin;
    let Some(opts) = opts else {
        return Ok(CommandOrigin::Client);
    };
    let value: Option<String> = opts.get("origin").map_err(|e| e.to_string())?;
    match value.as_deref() {
        None | Some("client") => Ok(CommandOrigin::Client),
        Some("tui") => Ok(CommandOrigin::Tui),
        Some("headless") => Ok(CommandOrigin::Headless),
        Some(other) => Err(format!("origin {other:?} is not tui, headless or client")),
    }
}

#[cfg(test)]
mod tests;
