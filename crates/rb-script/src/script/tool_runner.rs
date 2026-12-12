//! Running the tools a script or a data file defined.
//!
//! [`LuaRunTool`] calls a Lua function as a callback on the VM's actor, so a
//! tool that waits (a timer, a process) holds up no other session and no other
//! tool. [`ProcessTool`] starts one program through the session's `Exec`. Both
//! are plain [`Tool`]s: the executor gates them, fires the hooks around them,
//! caps their output and records their results like any built-in.

use super::api::host::Bridge;
use super::tool_spec::{Action, Args, ToolSpec};
use crate::script::actor::ActorLink;
use async_trait::async_trait;
use mlua::{IntoLua, Lua, MultiValue, Value};
use rb_lua::CallbackTable;
use rb_lua::actor::{CallError, Callback};
use rb_lua::attribution::{Owner, Root};
use rb_schema::plugin::{Access, GrantState};
use rb_schema::registry::Origin;
use rb_tools::exec::{
    ExecOutcome, ExecPurpose, NON_INTERACTIVE_ENV, ProcessSpec, Run, RunOptions, StdinSpec, Stream,
};
use rb_tools::live_output::LiveOutput;
use rb_tools::schema_check;
use rb_tools::{Tool, ToolContext, ToolDescriptor, ToolOutput};
use serde_json::Value as Json;
use std::collections::{BTreeMap, VecDeque};
use std::os::unix::process::ExitStatusExt;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The CPU one resume of a tool's function may spend (plugins 8.3).
const RUN_BUDGET: Duration = Duration::from_secs(2);
/// The CPU a function that makes a process tool's arguments may spend.
const ARGS_BUDGET: Duration = Duration::from_millis(250);
/// The wall clock for the same function, which waits its turn on the actor.
const ARGS_WALL: Duration = Duration::from_secs(5);
/// Consecutive failures after which a tool answers with the fixed error for
/// the rest of the session (plugins 9.2).
pub const MAX_FAILURES: u32 = 3;
/// The longest error text a model reads from a tool that raised.
const ERROR_TEXT_MAX: usize = 1000;
/// How many calls' argument lists a process tool remembers between the check
/// of a call and its run. A call is judged and run within one batch, and an
/// approval may come late, so this is far more than a batch holds.
const ARGV_CACHE: usize = 1024;
/// What `ctx.exec` waits for a process unless the spec says.
const EXEC_TIMEOUT: Duration = Duration::from_secs(60);

/// What a plugin may do that the tools need to know: the grants it holds and
/// the programs its code may start.
#[derive(Clone, Debug, Default)]
pub struct PluginFacts {
    pub grants: Vec<GrantState>,
    pub process: Access,
}

/// What a running tool needs of the VM it belongs to.
pub struct ToolHost {
    pub actor: ActorLink,
    pub callbacks: Arc<Mutex<CallbackTable>>,
    pub bridge: Arc<Bridge>,
    pub plugins: Mutex<BTreeMap<String, PluginFacts>>,
}

/// One registered tool: its spec, who defined it, and how it has fared.
pub struct ToolDef {
    pub spec: ToolSpec,
    pub owner: Owner,
    pub origin: Origin,
    /// Put on every request of the tool: who defined it.
    pub tags: Vec<String>,
    /// The id of the `run` function in the VM's callback table.
    pub run: Option<String>,
    /// The id of the function that makes a process tool's arguments.
    pub args: Option<String>,
    failures: AtomicU32,
    /// The argument list the permission layer judged for a call, by the
    /// call's id and input.
    argv: Mutex<VecDeque<(ArgvKey, Vec<String>)>>,
}

/// A call as the argument cache knows it: its id, and its input as text.
type ArgvKey = (String, String);

impl ToolDef {
    pub fn new(
        spec: ToolSpec,
        owner: Owner,
        origin: Origin,
        run: Option<String>,
        args: Option<String>,
    ) -> Self {
        let tags = match &owner {
            Owner::Plugin(name) => vec!["tool:plugin".to_string(), format!("plugin:{name}")],
            Owner::Project => vec!["tool:project".to_string()],
            Owner::User | Owner::Host => vec!["tool:user".to_string()],
        };
        Self {
            spec,
            owner,
            origin,
            tags,
            run,
            args,
            failures: AtomicU32::new(0),
            argv: Mutex::new(VecDeque::new()),
        }
    }

    /// Whether the tool failed [`MAX_FAILURES`] times in a row.
    pub fn unavailable(&self) -> bool {
        self.failures.load(Ordering::Relaxed) >= MAX_FAILURES
    }

    fn succeeded(&self) {
        self.failures.store(0, Ordering::Relaxed);
    }

    /// Count a failure. True when it was the one that made the tool
    /// unavailable.
    fn failed(&self) -> bool {
        self.failures.fetch_add(1, Ordering::Relaxed) + 1 == MAX_FAILURES
    }

    fn fixed_error(&self) -> String {
        format!(
            "Tool {} is unavailable for the rest of this session after repeated failures.",
            self.spec.name
        )
    }

    /// Keep `argv` as what call `key` runs, unless the call already has one:
    /// the first list is the one the permission layer judged. Returns the
    /// list the call runs.
    fn remember_argv(&self, key: ArgvKey, argv: Vec<String>) -> Vec<String> {
        let mut cache = self.argv.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, known)) = cache.iter().find(|(known, _)| known == &key) {
            return known.clone();
        }
        if cache.len() >= ARGV_CACHE {
            cache.pop_front();
        }
        cache.push_back((key, argv.clone()));
        argv
    }

    fn remembered_argv(&self, key: &ArgvKey) -> Option<Vec<String>> {
        self.argv
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .find(|(known, _)| known == key)
            .map(|(_, argv)| argv.clone())
    }
}

/// The tool for `def`, ready to put in a session's tool set.
pub fn build(def: &Arc<ToolDef>, host: &Arc<ToolHost>) -> Arc<dyn Tool> {
    match &def.spec.action {
        Action::Run => Arc::new(LuaRunTool {
            descriptor: def.spec.descriptor(&def.tags, None),
            def: def.clone(),
            host: host.clone(),
        }),
        Action::Command(_) => Arc::new(ProcessTool {
            descriptor: def.spec.descriptor(&def.tags, None),
            def: def.clone(),
            host: host.clone(),
        }),
    }
}

/// Why a Lua callback of a tool gave no result.
enum Failure {
    /// The turn or the call was cancelled. Not the tool's fault.
    Cancelled,
    /// The function raised, ran out of time or returned something else than
    /// a result.
    Raised(String),
}

impl From<CallError> for Failure {
    fn from(error: CallError) -> Self {
        match error {
            CallError::Cancelled => Failure::Cancelled,
            other => Failure::Raised(clean_error(&other.to_string())),
        }
    }
}

/// An error as the model should read it: the message, with no Lua stack, cut
/// to a sensible length.
fn clean_error(text: &str) -> String {
    let text = text.split("\nstack traceback:").next().unwrap_or(text);
    let text = text.strip_prefix("runtime error: ").unwrap_or(text).trim();
    truncate(text, ERROR_TEXT_MAX)
}

fn truncate(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let mut cut = max;
    while !text.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}...", &text[..cut])
}

/// `text` cut to `max` bytes at a character boundary, with a marker saying so.
fn cap_bytes(text: String, max: usize) -> String {
    if text.len() <= max {
        return text;
    }
    let mut cut = max;
    while !text.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}\n[output truncated at {max} bytes]", &text[..cut])
}

/// What a `run` function returned.
struct Returned {
    output: String,
    is_error: bool,
    display: Option<Json>,
}

fn read_return(value: Value) -> mlua::Result<Returned> {
    let bad = |reason: &str| mlua::Error::RuntimeError(reason.to_string());
    match value {
        Value::String(text) => Ok(Returned {
            output: text.to_str()?.to_string(),
            is_error: false,
            display: None,
        }),
        Value::Table(table) => {
            let mut returned = Returned {
                output: String::new(),
                is_error: false,
                display: None,
            };
            let mut has_output = false;
            for pair in table.pairs::<Value, Value>() {
                let (key, value) = pair?;
                let Value::String(key) = key else {
                    return Err(bad("the returned table has a key that is not a name"));
                };
                match key.to_str()?.as_ref() {
                    "output" => match value {
                        Value::String(text) => {
                            returned.output = text.to_str()?.to_string();
                            has_output = true;
                        }
                        _ => return Err(bad("the returned output must be a string")),
                    },
                    "is_error" => match value {
                        Value::Boolean(flag) => returned.is_error = flag,
                        _ => return Err(bad("the returned is_error must be a boolean")),
                    },
                    "display" => {
                        returned.display =
                            Some(rb_lua::json::from_lua(&value).map_err(|e| {
                                bad(&format!("the returned display is not data: {e}"))
                            })?);
                    }
                    other => {
                        return Err(bad(&format!(
                            "the returned table has an unknown key {other:?} (known: output, \
                             is_error, display)"
                        )));
                    }
                }
            }
            if !has_output {
                return Err(bad("the returned table has no output"));
            }
            Ok(returned)
        }
        Value::Nil => Err(bad("returned nothing: return a string or { output = ... }")),
        other => Err(bad(&format!(
            "returned a {}: return a string or {{ output = ... }}",
            match other.type_name() {
                "integer" => "number",
                name => name,
            }
        ))),
    }
}

/// The result of `ctx.exec`: an absent code or signal is `nil`, as the
/// spec's `integer?` says.
struct JsonOut(Json);

impl IntoLua for JsonOut {
    fn into_lua(self, lua: &Lua) -> mlua::Result<Value> {
        rb_lua::json::to_lua_plain(lua, &self.0)
    }
}

impl ToolHost {
    fn facts_of(&self, owner: &Owner) -> PluginFacts {
        match owner {
            Owner::Plugin(name) => self
                .plugins
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(name)
                .cloned()
                .unwrap_or_default(),
            _ => PluginFacts {
                grants: Vec::new(),
                process: Access::Any,
            },
        }
    }
}

/// A Lua function as a tool.
pub struct LuaRunTool {
    descriptor: ToolDescriptor,
    def: Arc<ToolDef>,
    host: Arc<ToolHost>,
}

#[async_trait]
impl Tool for LuaRunTool {
    fn descriptor(&self) -> &ToolDescriptor {
        &self.descriptor
    }

    fn validate_input(&self, input: &Json) -> Result<(), String> {
        schema_check::validate(&self.def.spec.input_schema, input)
    }

    fn normalize_input(&self, input: &mut Json) {
        schema_check::normalize_input(&self.def.spec.input_schema, input);
    }

    async fn run(&self, mut input: Json, ctx: &ToolContext) -> ToolOutput {
        let def = &self.def;
        if def.unavailable() {
            return ToolOutput::error(def.fixed_error());
        }
        schema_check::normalize_input(&def.spec.input_schema, &mut input);
        match self.call(input, ctx).await {
            Ok(returned) => {
                def.succeeded();
                let mut output = returned.output;
                if let Some(max) = def.spec.max_output_bytes {
                    output = cap_bytes(output, max);
                }
                let mut result = if returned.is_error {
                    ToolOutput::error(output)
                } else {
                    ToolOutput::ok(output)
                };
                if let Some(display) = returned.display {
                    result = result.with_display(display);
                }
                result
            }
            Err(Failure::Cancelled) => ToolOutput::error(format!(
                "Tool {} was cancelled before it finished.",
                def.spec.name
            )),
            Err(Failure::Raised(message)) => {
                if def.failed() {
                    tracing::warn!(
                        target: "rustbucket::plugin",
                        tool = %def.spec.name,
                        owner = %def.owner.key(),
                        "{} failed {MAX_FAILURES} times in a row and is unavailable for the \
                         session: {message}",
                        def.spec.name
                    );
                }
                ToolOutput::error(format!("Tool {} failed: {message}", def.spec.name))
            }
        }
    }
}

/// What `ctx` gives the function, made on the actor from plain data.
struct CtxData {
    tool: String,
    owner: Owner,
    session_id: String,
    tool_use_id: String,
    cwd: String,
    agent: Option<String>,
    roots: Vec<String>,
    exec: rb_tools::exec::Exec,
    cancel: Option<tokio_util::sync::CancellationToken>,
    live: Option<std::sync::Weak<LiveOutput>>,
    bridge: Arc<Bridge>,
    facts: PluginFacts,
}

impl LuaRunTool {
    async fn call(&self, input: Json, ctx: &ToolContext) -> Result<Returned, Failure> {
        let def = &self.def;
        if ctx.cancel.as_ref().is_some_and(|c| c.is_cancelled()) {
            return Err(Failure::Cancelled);
        }
        let session = (!ctx.session_id.is_empty()).then(|| ctx.session_id.clone());
        let spec = Callback {
            label: format!("tool {}", def.spec.name),
            root: Root::new(def.owner.clone(), format!("tool {}", def.spec.name)),
            session: session.clone(),
            // A tool runs for the model's call, not for a command of the user.
            user_started: false,
            budget: RUN_BUDGET,
            exceeded: "tool budget exceeded",
        };
        let token = self
            .host
            .actor
            .scopes()
            .callback_token(session.as_deref(), true);
        let mut roots = vec![ctx.cwd.to_string_lossy().into_owned()];
        for root in ctx.roots.read_roots() {
            let root = root.to_string_lossy().into_owned();
            if !roots.contains(&root) {
                roots.push(root);
            }
        }
        // The call owns the feed to the clients. The function holds a weak
        // handle: the ctx table lives in the VM until it is collected, and a
        // strong one would keep the turn's event channel open past the call.
        let live = ctx
            .progress
            .clone()
            .map(|sink| Arc::new(LiveOutput::start(sink)));
        let data = CtxData {
            tool: def.spec.name.clone(),
            owner: def.owner.clone(),
            session_id: ctx.session_id.clone(),
            tool_use_id: ctx.tool_use_id.clone(),
            cwd: ctx.cwd.to_string_lossy().into_owned(),
            agent: ctx.agent.clone(),
            roots,
            exec: ctx.exec.clone(),
            cancel: ctx.cancel.clone(),
            live: live.as_ref().map(Arc::downgrade),
            bridge: self.host.bridge.clone(),
            facts: self.host.facts_of(&def.owner),
        };
        let callbacks = self.host.callbacks.clone();
        let id = def.run.clone().unwrap_or_default();
        let call = self.host.actor.call(
            spec,
            token,
            def.spec.timeout,
            move |lua| {
                let function = callbacks
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .function(lua, &id)?
                    .ok_or_else(|| {
                        mlua::Error::RuntimeError("the tool's function is gone".to_string())
                    })?;
                let input = rb_lua::json::to_lua(lua, &input)?;
                let ctx = make_ctx(lua, data)?;
                Ok((
                    function,
                    MultiValue::from_vec(vec![input, Value::Table(ctx)]),
                ))
            },
            |_, values| read_return(rb_lua::actor::first(values)),
        );
        let result = match &ctx.cancel {
            Some(cancel) => {
                // The call is polled first, so the callback has its guard
                // before the cancel can drop it.
                tokio::select! {
                    biased;
                    result = call => result,
                    _ = cancel.cancelled() => Err(CallError::Cancelled),
                }
            }
            None => call.await,
        };
        // The feed to the clients ends with the call.
        drop(live);
        result.map_err(Failure::from)
    }
}

/// The `ctx` table of lua-api 6.1.
fn make_ctx(lua: &Lua, data: CtxData) -> mlua::Result<mlua::Table> {
    let table = lua.create_table()?;
    table.set("session_id", data.session_id.as_str())?;
    table.set("tool_use_id", data.tool_use_id.as_str())?;
    table.set("cwd", data.cwd.as_str())?;
    if let Some(agent) = &data.agent {
        table.set("agent", agent.as_str())?;
    }
    table.set("roots", data.roots.clone())?;

    let live = data.live.clone();
    table.set(
        "progress",
        lua.create_function(move |_, text: String| {
            if let Some(live) = live.as_ref().and_then(std::sync::Weak::upgrade) {
                live.push(text.as_bytes());
            }
            Ok(())
        })?,
    )?;

    let cancel = data.cancel.clone();
    table.set(
        "cancelled",
        lua.create_function(move |lua, ()| {
            let turn = cancel.as_ref().is_some_and(|c| c.is_cancelled());
            let scope = rb_lua::actor::scope_token(lua, rb_lua::actor::Scope::Callback)
                .map(|token| token.is_cancelled())
                .unwrap_or(false);
            Ok(turn || scope)
        })?,
    )?;

    let exec_data = ExecData {
        tool: data.tool.clone(),
        cwd: data.cwd.clone(),
        exec: data.exec.clone(),
        cancel: data.cancel.clone(),
        owner: data.owner.clone(),
        process: data.facts.process.clone(),
    };
    table.set(
        "exec",
        rb_lua::actor::waiting_function(lua, "ctx.exec", move |_, spec: mlua::Table| {
            let request = ExecRequest::read(&spec, &exec_data)?;
            let exec = exec_data.exec.clone();
            let cancel = exec_data.cancel.clone();
            Ok(async move { request.run(&exec, cancel.as_ref()).await.map(JsonOut) })
        })?,
    )?;

    let state = lua.create_table()?;
    let name = data.tool.clone();
    let owner = data.owner.key();
    let session = data.session_id.clone();
    let bridge = data.bridge.clone();
    state.set(
        "get",
        lua.create_function(move |lua, key: String| {
            let key = state_key(&name, &key)?;
            let host = bridge.get("ctx.state.get")?;
            match host.state_get(&session, &owner, &key) {
                Some(value) => rb_lua::json::to_lua(lua, &value),
                None => Ok(Value::Nil),
            }
        })?,
    )?;
    let name = data.tool.clone();
    let owner = data.owner.key();
    let session = data.session_id.clone();
    let bridge = data.bridge.clone();
    state.set(
        "set",
        lua.create_function(move |_, (key, value): (String, Value)| {
            let key = state_key(&name, &key)?;
            let value = rb_lua::json::from_lua(&value)
                .map_err(|e| mlua::Error::RuntimeError(format!("ctx.state.set: {e}")))?;
            let host = bridge.get("ctx.state.set")?;
            host.state_set(&session, &owner, &key, value)
                .map_err(|e| mlua::Error::RuntimeError(format!("ctx.state.set: {e}")))
        })?,
    )?;
    table.set("state", state)?;
    Ok(table)
}

/// A tool's own key in the session's state: per tool, per owner.
fn state_key(tool: &str, key: &str) -> mlua::Result<String> {
    if key.is_empty() || key.len() > 64 {
        return Err(mlua::Error::RuntimeError(format!(
            "ctx.state: the key must be 1 to 64 bytes, not {}",
            key.len()
        )));
    }
    Ok(format!("tool.{tool}.{key}"))
}

struct ExecData {
    tool: String,
    cwd: String,
    exec: rb_tools::exec::Exec,
    cancel: Option<tokio_util::sync::CancellationToken>,
    owner: Owner,
    process: Access,
}

/// `ctx.exec`'s spec (`lua-api.md` 2.2).
struct ExecRequest {
    spec: ProcessSpec,
}

impl ExecRequest {
    fn read(table: &mlua::Table, data: &ExecData) -> mlua::Result<Self> {
        let fail = |reason: String| mlua::Error::RuntimeError(format!("ctx.exec: {reason}"));
        let mut cmd: Option<String> = None;
        let mut args: Vec<String> = Vec::new();
        let mut cwd = data.cwd.clone();
        let mut env: BTreeMap<String, String> = BTreeMap::new();
        let mut env_clear = false;
        let mut stdin: Option<String> = None;
        let mut timeout = EXEC_TIMEOUT;
        let mut max_output = super::tool_spec::COMMAND_OUTPUT_BYTES;
        for pair in table.pairs::<Value, Value>() {
            let (key, value) = pair?;
            let Value::String(key) = key else {
                return Err(fail("the spec has a key that is not a name".to_string()));
            };
            let key = key.to_str()?.to_string();
            let text = |value: &Value, what: &str| -> mlua::Result<String> {
                match value {
                    Value::String(text) => Ok(text.to_str()?.to_string()),
                    _ => Err(fail(format!("{what} must be a string"))),
                }
            };
            let whole = |value: &Value, what: &str| -> mlua::Result<u64> {
                match value {
                    Value::Integer(n) if *n >= 0 => Ok(*n as u64),
                    _ => Err(fail(format!("{what} must be a non-negative integer"))),
                }
            };
            match key.as_str() {
                "cmd" => cmd = Some(text(&value, "cmd")?),
                "args" => {
                    let json =
                        rb_lua::json::from_lua(&value).map_err(|e| fail(format!("args: {e}")))?;
                    args = string_list(&json)
                        .ok_or_else(|| fail("args must be a list of strings".into()))?;
                }
                "cwd" => cwd = text(&value, "cwd")?,
                "env" => {
                    let json =
                        rb_lua::json::from_lua(&value).map_err(|e| fail(format!("env: {e}")))?;
                    let Some(vars) = json.as_object() else {
                        return Err(fail("env must be a table of strings".into()));
                    };
                    for (name, value) in vars {
                        let Some(value) = value.as_str() else {
                            return Err(fail(format!("env.{name} must be a string")));
                        };
                        env.insert(name.clone(), value.to_string());
                    }
                }
                "env_clear" => match value {
                    Value::Boolean(flag) => env_clear = flag,
                    _ => return Err(fail("env_clear must be a boolean".into())),
                },
                "stdin" => stdin = Some(text(&value, "stdin")?),
                "timeout_ms" => timeout = Duration::from_millis(whole(&value, "timeout_ms")?),
                "max_output_bytes" => max_output = whole(&value, "max_output_bytes")? as usize,
                other => {
                    return Err(fail(format!(
                        "unknown key {other:?} (known: cmd, args, cwd, env, env_clear, stdin, \
                         timeout_ms, max_output_bytes)"
                    )));
                }
            }
        }
        let cmd = cmd.ok_or_else(|| fail("cmd is required".into()))?;
        let allowed = match &data.process {
            Access::Any => true,
            Access::None => false,
            Access::Only(programs) => programs.contains(&cmd),
        };
        if !allowed {
            return Err(fail(format!(
                "{} may not start {cmd:?}: its manifest does not list it under \
                 capabilities.process",
                data.owner.key()
            )));
        }
        let mut spec = ProcessSpec::new(
            cmd,
            cwd,
            ExecPurpose::Tool {
                name: data.tool.clone(),
            },
        )
        .args(args)
        .max_output_bytes(max_output.max(1));
        if !timeout.is_zero() {
            spec = spec.timeout(timeout);
        }
        if let Some(text) = stdin {
            spec = spec.stdin(StdinSpec::Bytes(text.into_bytes()));
        }
        if env_clear {
            spec.env.remove = std::env::vars_os().map(|(name, _)| name).collect();
        }
        for (name, value) in env {
            spec.env.set(name, value);
        }
        Ok(Self { spec })
    }

    async fn run(
        self,
        exec: &rb_tools::exec::Exec,
        cancel: Option<&tokio_util::sync::CancellationToken>,
    ) -> Result<Json, String> {
        let outcome = exec
            .capture(self.spec, cancel)
            .await
            .map_err(|e| e.to_string())?;
        let text = |stream: &Stream| String::from_utf8_lossy(&stream.bytes).into_owned();
        Ok(match outcome {
            ExecOutcome::Completed(capture) => serde_json::json!({
                "code": capture.exit.code(),
                "signal": capture.exit.signal(),
                "stdout": text(&capture.stdout),
                "stderr": text(&capture.stderr),
                "timed_out": false,
                "truncated": capture.stdout.truncated || capture.stderr.truncated,
            }),
            ExecOutcome::TimedOut(partial) => serde_json::json!({
                "code": null,
                "signal": null,
                "stdout": text(&partial.stdout),
                "stderr": text(&partial.stderr),
                "timed_out": true,
                "truncated": partial.stdout.truncated || partial.stderr.truncated,
            }),
            ExecOutcome::Cancelled(_) => return Err("cancelled".to_string()),
        })
    }
}

fn string_list(value: &Json) -> Option<Vec<String>> {
    match value {
        Json::Array(items) => items
            .iter()
            .map(|item| item.as_str().map(str::to_string))
            .collect(),
        Json::Object(map) if map.is_empty() => Some(Vec::new()),
        _ => None,
    }
}

/// A declarative tool: one program, started with no shell.
pub struct ProcessTool {
    descriptor: ToolDescriptor,
    def: Arc<ToolDef>,
    host: Arc<ToolHost>,
}

impl ProcessTool {
    fn command(&self) -> &super::tool_spec::CommandSpec {
        match &self.def.spec.action {
            Action::Command(command) => command,
            Action::Run => unreachable!("a process tool has a command"),
        }
    }

    /// The arguments a function makes for `input`: it runs under a short
    /// budget and may not wait for long.
    async fn make_argv(&self, input: &Json) -> Result<Vec<String>, Failure> {
        let def = &self.def;
        let spec = Callback {
            label: format!("tool {} args", def.spec.name),
            root: Root::new(def.owner.clone(), format!("tool {} args", def.spec.name)),
            // The permission check has no session to scope it to.
            session: None,
            user_started: false,
            budget: ARGS_BUDGET,
            exceeded: "args budget exceeded",
        };
        let token = self.host.actor.scopes().callback_token(None, true);
        let callbacks = self.host.callbacks.clone();
        let id = def.args.clone().unwrap_or_default();
        let input = input.clone();
        self.host
            .actor
            .call(
                spec,
                token,
                ARGS_WALL,
                move |lua| {
                    let function = callbacks
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .function(lua, &id)?
                        .ok_or_else(|| {
                            mlua::Error::RuntimeError("the args function is gone".to_string())
                        })?;
                    let input = rb_lua::json::to_lua(lua, &input)?;
                    Ok((function, MultiValue::from_vec(vec![input])))
                },
                |_, values| {
                    let json = rb_lua::json::from_lua(&rb_lua::actor::first(values))
                        .map_err(|e| mlua::Error::RuntimeError(format!("args: {e}")))?;
                    string_list(&json).ok_or_else(|| {
                        mlua::Error::RuntimeError("args must return a list of strings".to_string())
                    })
                },
            )
            .await
            .map_err(Failure::from)
    }

    /// The argument list call `call_id` runs: the one already made for it,
    /// or the one the function makes now.
    async fn judged_argv(&self, call_id: &str, input: &Json) -> Result<Vec<String>, String> {
        let def = &self.def;
        // The key is the input the tool runs with, defaults filled in, so the
        // check of a call from outside a turn and its run agree.
        let mut input = input.clone();
        schema_check::normalize_input(&def.spec.input_schema, &mut input);
        let key = (call_id.to_string(), input.to_string());
        if let Some(argv) = def.remembered_argv(&key) {
            return Ok(argv);
        }
        if def.unavailable() {
            return Err(def.fixed_error());
        }
        match self.make_argv(&input).await {
            Ok(argv) => {
                def.succeeded();
                Ok(def.remember_argv(key, argv))
            }
            Err(Failure::Cancelled) => Err(format!(
                "Tool {} was cancelled before it started.",
                def.spec.name
            )),
            Err(Failure::Raised(message)) => {
                def.failed();
                Err(format!("Tool {} failed: {message}", def.spec.name))
            }
        }
    }

    fn process_spec(&self, argv: Vec<String>, ctx: &ToolContext) -> ProcessSpec {
        let command = self.command();
        let mut spec = ProcessSpec::new(
            command.program.clone(),
            ctx.cwd.clone(),
            ExecPurpose::Tool {
                name: self.def.spec.name.clone(),
            },
        )
        .args(argv)
        .timeout(self.def.spec.timeout)
        .max_output_bytes(
            self.def
                .spec
                .max_output_bytes
                .unwrap_or(super::tool_spec::COMMAND_OUTPUT_BYTES),
        );
        for (name, value) in NON_INTERACTIVE_ENV {
            spec.env.set(name, value);
        }
        for (name, value) in &command.env {
            spec.env.set(name.clone(), value.clone());
        }
        spec
    }
}

#[async_trait]
impl Tool for ProcessTool {
    fn descriptor(&self) -> &ToolDescriptor {
        &self.descriptor
    }

    fn validate_input(&self, input: &Json) -> Result<(), String> {
        schema_check::validate(&self.def.spec.input_schema, input)
    }

    fn normalize_input(&self, input: &mut Json) {
        schema_check::normalize_input(&self.def.spec.input_schema, input);
    }

    /// With arguments a function makes, the command line the gate judges is
    /// the one the function made for this call, so a rule sees what runs. The
    /// function runs once per call: the list it made first is kept, and `run`
    /// takes it from there.
    async fn descriptor_for(
        &self,
        call_id: &str,
        input: &Json,
    ) -> Result<Option<ToolDescriptor>, String> {
        if self.command().args != Args::Function {
            return Ok(None);
        }
        let argv = self.judged_argv(call_id, input).await?;
        Ok(Some(self.def.spec.descriptor(&self.def.tags, Some(&argv))))
    }

    async fn run(&self, mut input: Json, ctx: &ToolContext) -> ToolOutput {
        let def = &self.def;
        if def.unavailable() {
            return ToolOutput::error(def.fixed_error());
        }
        schema_check::normalize_input(&def.spec.input_schema, &mut input);
        let argv = match &self.command().args {
            Args::Static(argv) => argv.clone(),
            // What the permission layer judged is what runs. A call nothing
            // judged does not run: the function would make a list no rule saw.
            Args::Function => {
                match def.remembered_argv(&(ctx.tool_use_id.clone(), input.to_string())) {
                    Some(argv) => argv,
                    None => {
                        return ToolOutput::error(format!(
                            "Tool {} did not run: its command line was not checked for this call.",
                            def.spec.name
                        ));
                    }
                }
            }
        };
        let mut spec = self.process_spec(argv, ctx);
        if let Some(param) = &self.command().stdin_param {
            let Some(text) = input[param].as_str() else {
                return ToolOutput::error(format!("Expected string input {param} for stdin"));
            };
            spec.stdin = StdinSpec::Bytes(text.as_bytes().to_vec());
        }
        let live = ctx.progress.clone().map(LiveOutput::start);
        let run = ctx
            .exec
            .run(
                spec,
                RunOptions {
                    cancel: ctx.cancel.as_ref(),
                    live: live.as_ref(),
                    linger: false,
                },
            )
            .await;
        let outcome = match run {
            Ok(Run::Finished(outcome)) => outcome,
            Ok(Run::Lingering(_)) => {
                return ToolOutput::error("the process left processes behind".to_string());
            }
            Err(error) => return ToolOutput::error(error.to_string()),
        };
        outcome_text(
            outcome,
            self.def.spec.nonzero_is_error,
            self.def.spec.timeout,
        )
    }
}

/// The result of a finished process tool call.
fn outcome_text(outcome: ExecOutcome, nonzero_is_error: bool, timeout: Duration) -> ToolOutput {
    let streams = |stdout: &Stream, stderr: &Stream| -> Vec<String> {
        let mut parts = Vec::new();
        let out = stdout.text();
        if !out.is_empty() {
            parts.push(out);
        }
        let err = stderr.text();
        if !err.is_empty() {
            parts.push(format!("stderr:\n{err}"));
        }
        parts
    };
    match outcome {
        ExecOutcome::Completed(capture) => {
            let mut parts = streams(&capture.stdout, &capture.stderr);
            let failed = !capture.exit.success();
            match (capture.exit.code(), capture.exit.signal()) {
                (Some(0), _) => {}
                (Some(code), _) => parts.push(format!("exit code {code}")),
                (None, Some(signal)) => parts.push(format!("terminated by signal {signal}")),
                (None, None) => parts.push("did not exit normally".to_string()),
            }
            if parts.is_empty() {
                parts.push("(no output)".to_string());
            }
            let text = parts.join("\n\n");
            if failed && nonzero_is_error {
                ToolOutput::error(text)
            } else {
                ToolOutput::ok(text)
            }
        }
        ExecOutcome::TimedOut(partial) => {
            let mut parts = vec![format!(
                "timed out after {} ms and was killed",
                timeout.as_millis()
            )];
            parts.extend(streams(&partial.stdout, &partial.stderr));
            ToolOutput::error(parts.join("\n\n"))
        }
        ExecOutcome::Cancelled(partial) => {
            let mut parts = vec!["cancelled".to_string()];
            parts.extend(streams(&partial.stdout, &partial.stderr));
            ToolOutput::error(parts.join("\n\n"))
        }
    }
}
