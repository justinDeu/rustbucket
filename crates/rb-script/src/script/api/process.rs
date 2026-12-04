//! `rb.process` (`lua-api.md` 2.2): programs, for plugins that declared
//! `process`.
//!
//! Every program starts through the session's `Exec` with the purpose
//! `Helper`, so an exec wrapper (a sandbox launcher) rewrites it like any
//! other process. No shell is involved: `cmd` is the program and `args` its
//! arguments. A plugin's `cmd` must be listed under `capabilities.process`.
//!
//! `run` waits for the process and kills its group when the callback's scope
//! ends. `spawn` hands back a handle for a long-lived child. The handle kills
//! the child's group when it is collected, so a plugin that wants a server
//! to outlive a function keeps the handle.

use super::access::check_process;
use super::authority::Caller;
use super::context::ContextCell;
use super::fail;
use mlua::{
    AnyUserData, Function, IntoLua, Lua, Table, UserData, UserDataFields, UserDataMethods, Value,
};
use rb_lua::doc::{FnDoc, Phase, VmKind, bind};
use rb_tools::exec::{
    BoxRead, Exec, ExecOutcome, ExecPurpose, ProcessControl, ProcessSpec, Signal, StdinSpec, Stream,
};
use std::os::unix::process::ExitStatusExt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

const DEFAULT_RUN_TIMEOUT: Duration = Duration::from_secs(60);
const DEFAULT_MAX_OUTPUT: usize = 1024 * 1024;
/// The longest line `read_line` returns whole. A longer one comes in pieces.
const MAX_LINE: usize = 256 * 1024;
/// Lines a stream holds for a script that reads slowly, before the child
/// feels the full pipe.
const LINES_HELD: usize = 64;

const READ_LINE_KEY: &str = "rb.process.ProcessHandle.read_line";
const WAIT_KEY: &str = "rb.process.ProcessHandle.wait";

/// What `rb.process` starts programs with: the session's `Exec` of each call,
/// built as the engine builds it for the shell tool (`Engine::session_exec`).
#[derive(Clone)]
pub struct ProcessApi {
    /// The engine's own `Exec`, which `LuaHost::set_exec` sets before any
    /// script runs.
    pub exec: Arc<Mutex<Exec>>,
    /// The wrappers scripts registered (`rb.exec`), outermost in the chain.
    pub wrapper: Arc<dyn rb_tools::exec::ExecWrapper>,
    /// Where the session's mode is asked.
    pub sessions: Arc<super::host::Bridge>,
    pub context: ContextCell,
}

/// A `ProcessSpec` of `lua-api.md` 2.2, parsed and checked.
struct Request {
    spec: ProcessSpec,
    /// Set by the caller: whether the spec named a timeout, for `spawn`.
    timeout: Option<Duration>,
}

fn text(what: &str, key: &str, value: &Value) -> mlua::Result<String> {
    match value {
        Value::String(text) => Ok(text.to_str()?.to_string()),
        _ => Err(fail(what, format!("{key} must be a string"))),
    }
}

fn whole(what: &str, key: &str, value: &Value) -> mlua::Result<u64> {
    match value {
        Value::Integer(n) if *n >= 0 => Ok(*n as u64),
        _ => Err(fail(what, format!("{key} must be a non-negative integer"))),
    }
}

impl ProcessApi {
    fn read(&self, lua: &Lua, what: &str, table: &Table) -> mlua::Result<Request> {
        let context = self.context.get();
        let mut cmd: Option<String> = None;
        let mut args: Vec<String> = Vec::new();
        let mut cwd: Option<String> = None;
        let mut env: Vec<(String, String)> = Vec::new();
        let mut env_clear = false;
        let mut stdin: Option<mlua::LuaString> = None;
        let mut timeout: Option<Duration> = None;
        let mut max_output = DEFAULT_MAX_OUTPUT;
        for pair in table.pairs::<Value, Value>() {
            let (key, value) = pair?;
            let Value::String(key) = key else {
                return Err(fail(what, "the spec has a key that is not a name"));
            };
            let key = key.to_str()?.to_string();
            match key.as_str() {
                "cmd" => cmd = Some(text(what, &key, &value)?),
                "args" => {
                    let Value::Table(list) = &value else {
                        return Err(fail(what, "args must be a list of strings"));
                    };
                    for item in list.sequence_values::<Value>() {
                        args.push(text(what, "args", &item?)?);
                    }
                }
                "cwd" => cwd = Some(text(what, &key, &value)?),
                "env" => {
                    let Value::Table(vars) = &value else {
                        return Err(fail(what, "env must be a table of strings"));
                    };
                    for pair in vars.pairs::<String, Value>() {
                        let (name, value) = pair?;
                        env.push((name.clone(), text(what, &format!("env.{name}"), &value)?));
                    }
                    env.sort();
                }
                "env_clear" => match value {
                    Value::Boolean(flag) => env_clear = flag,
                    _ => return Err(fail(what, "env_clear must be a boolean")),
                },
                "stdin" => match value {
                    Value::String(data) => stdin = Some(data),
                    _ => return Err(fail(what, "stdin must be a string")),
                },
                "timeout_ms" => {
                    let ms = whole(what, &key, &value)?;
                    timeout = Some(Duration::from_millis(ms));
                }
                "max_output_bytes" => max_output = whole(what, &key, &value)? as usize,
                other => {
                    return Err(fail(
                        what,
                        format!(
                            "unknown key {other:?} (known: cmd, args, cwd, env, env_clear, stdin, \
                             timeout_ms, max_output_bytes)"
                        ),
                    ));
                }
            }
        }
        let cmd = cmd.ok_or_else(|| fail(what, "cmd is required"))?;
        if cmd.is_empty() {
            return Err(fail(what, "cmd is empty"));
        }
        check_process(lua, &Caller::now(lua), what, &cmd)?;
        let cwd = match cwd {
            Some(cwd) => super::access::absolute(&cwd, context.cwd.as_deref()),
            None => context
                .cwd
                .clone()
                .or_else(|| context.data_dir.clone())
                .or_else(|| std::env::current_dir().ok())
                .unwrap_or_else(|| PathBuf::from("/")),
        };
        let mut spec = ProcessSpec::new(cmd, cwd, ExecPurpose::Helper)
            .args(args)
            .max_output_bytes(max_output.max(1));
        spec.stdin = match stdin {
            Some(data) => StdinSpec::Bytes(data.as_bytes().to_vec()),
            None => StdinSpec::Null,
        };
        if env_clear {
            spec.env.remove = std::env::vars_os().map(|(name, _)| name).collect();
        }
        for (name, value) in env {
            spec.env.set(name, value);
        }
        Ok(Request { spec, timeout })
    }

    /// The `Exec` of the calling session now: in a mode that keeps the
    /// repository's programs off, git runs none of them, as in the shell
    /// tool. The scripts' wrappers go last, so a sandbox launcher is
    /// outermost and wraps what the guard left.
    fn exec(&self, lua: &Lua, what: &str) -> mlua::Result<Exec> {
        let session = super::callback_session(lua, what)?;
        let mut exec = self.exec.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let guarded = self
            .sessions
            .bound()
            .is_some_and(|host| host.repo_programs_off(&session));
        if guarded {
            exec = exec.with_wrapper(Arc::new(rb_tools::git_guard::RepoProgramsOff));
        }
        Ok(exec.with_wrapper(self.wrapper.clone()))
    }
}

/// What `rb.process.run` returns.
struct Output {
    code: Option<i32>,
    signal: Option<i32>,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    timed_out: bool,
    truncated: bool,
}

impl Output {
    fn of(
        stdout: &Stream,
        stderr: &Stream,
        code: Option<i32>,
        signal: Option<i32>,
        timed_out: bool,
    ) -> Self {
        Self {
            code,
            signal,
            stdout: stdout.bytes.clone(),
            stderr: stderr.bytes.clone(),
            timed_out,
            truncated: stdout.truncated || stderr.truncated,
        }
    }
}

impl IntoLua for Output {
    fn into_lua(self, lua: &Lua) -> mlua::Result<Value> {
        let table = lua.create_table()?;
        table.set("code", self.code)?;
        table.set("signal", self.signal)?;
        table.set("stdout", lua.create_string(&self.stdout)?)?;
        table.set("stderr", lua.create_string(&self.stderr)?)?;
        table.set("timed_out", self.timed_out)?;
        table.set("truncated", self.truncated)?;
        Ok(Value::Table(table))
    }
}

/// A line read from a child, as bytes, or `nil` at the end of the stream.
struct Line(Option<Vec<u8>>);

impl IntoLua for Line {
    fn into_lua(self, lua: &Lua) -> mlua::Result<Value> {
        match self.0 {
            Some(bytes) => Ok(Value::String(lua.create_string(&bytes)?)),
            None => Ok(Value::Nil),
        }
    }
}

/// How a child ended, as `{ code, signal }`.
struct Exit(std::process::ExitStatus);

impl IntoLua for Exit {
    fn into_lua(self, lua: &Lua) -> mlua::Result<Value> {
        let table = lua.create_table()?;
        table.set("code", self.0.code())?;
        table.set("signal", self.0.signal())?;
        Ok(Value::Table(table))
    }
}

type Lines = Arc<tokio::sync::Mutex<mpsc::Receiver<Vec<u8>>>>;
type SharedHandle = Arc<tokio::sync::Mutex<Box<dyn rb_tools::exec::ProcessHandle>>>;

/// Read `reader` into lines for `read_line`.
fn read_lines(mut reader: BoxRead) -> Lines {
    let (tx, rx) = mpsc::channel::<Vec<u8>>(LINES_HELD);
    tokio::spawn(async move {
        let mut pending: Vec<u8> = Vec::new();
        let mut chunk = [0u8; 8192];
        loop {
            let n = match reader.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            };
            pending.extend_from_slice(&chunk[..n]);
            while let Some(at) = pending.iter().position(|byte| *byte == b'\n') {
                let mut line: Vec<u8> = pending.drain(..=at).collect();
                line.pop();
                if line.last() == Some(&b'\r') {
                    line.pop();
                }
                if tx.send(line).await.is_err() {
                    return;
                }
            }
            if pending.len() > MAX_LINE && tx.send(std::mem::take(&mut pending)).await.is_err() {
                return;
            }
        }
        if !pending.is_empty() {
            let _ = tx.send(pending).await;
        }
    });
    Arc::new(tokio::sync::Mutex::new(rx))
}

/// A child started with `rb.process.spawn`.
struct Child {
    pid: Option<u32>,
    control: Arc<dyn ProcessControl>,
    handle: SharedHandle,
    stdin: Mutex<Option<mpsc::UnboundedSender<Vec<u8>>>>,
    stdout: Lines,
    stderr: Lines,
}

impl Drop for Child {
    fn drop(&mut self) {
        if let Ok(mut handle) = self.handle.try_lock()
            && handle.try_wait().ok().flatten().is_some()
        {
            return;
        }
        self.control.signal(Signal::Kill);
    }
}

impl UserData for Child {
    fn add_fields<F: UserDataFields<Self>>(fields: &mut F) {
        fields.add_field_method_get("pid", |_, child| Ok(child.pid));
        fields.add_field_function_get("read_line", |lua, _| {
            lua.named_registry_value::<Function>(READ_LINE_KEY)
        });
        fields.add_field_function_get("wait", |lua, _| {
            lua.named_registry_value::<Function>(WAIT_KEY)
        });
    }

    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("write", |_, child, data: mlua::LuaString| {
            let sender = child.stdin.lock().unwrap_or_else(|e| e.into_inner());
            match sender.as_ref() {
                Some(sender) => sender
                    .send(data.as_bytes().to_vec())
                    .map_err(|_| fail("ProcessHandle:write", "the process closed its input")),
                None => Err(fail("ProcessHandle:write", "the input is closed")),
            }
        });
        methods.add_method("close_stdin", |_, child, ()| {
            child.stdin.lock().unwrap_or_else(|e| e.into_inner()).take();
            Ok(())
        });
        methods.add_method("kill", |_, child, ()| {
            child.control.signal(Signal::Kill);
            Ok(())
        });
    }
}

fn child_of(what: &str, value: &AnyUserData) -> mlua::Result<(Lines, Lines, SharedHandle)> {
    let child = value
        .borrow::<Child>()
        .map_err(|_| fail(what, "expected a process handle"))?;
    Ok((
        child.stdout.clone(),
        child.stderr.clone(),
        child.handle.clone(),
    ))
}

/// Find `name` on `PATH`: the first executable file of that name.
fn which(name: &str) -> Option<String> {
    use std::os::unix::fs::PermissionsExt;
    let executable = |path: &std::path::Path| {
        std::fs::metadata(path)
            .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
    };
    if name.contains('/') {
        let path = PathBuf::from(name);
        return executable(&path).then(|| path.to_string_lossy().into_owned());
    }
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|dir| dir.join(name))
        .find(|path| executable(path))
        .map(|path| path.to_string_lossy().into_owned())
}

pub fn install(lua: &Lua, api: ProcessApi) -> mlua::Result<()> {
    let ns = super::child_table(&rb_lua::rb_table(lua)?, lua, "process")?;
    let vms = [VmKind::Session];

    let runner = api.clone();
    let run = rb_lua::actor::waiting_function(lua, "rb.process.run", move |lua, spec: Table| {
        let what = "rb.process.run";
        let mut request = runner.read(lua, what, &spec)?;
        let timeout = request.timeout.unwrap_or(DEFAULT_RUN_TIMEOUT);
        if timeout.is_zero() {
            return Err(fail(
                what,
                "timeout_ms must be at least 1: only spawn runs without one",
            ));
        }
        request.spec = request.spec.timeout(timeout);
        let exec = runner.exec(lua, what)?;
        // The process runs in a task of its own so that dropping the call
        // (its scope ended) can still kill the process group: the token
        // fires when the guard drops, and the task sees it.
        let cancel = CancellationToken::new();
        let guard = cancel.clone().drop_guard();
        let lease = crate::script::actor::ActorLink::of(lua)
            .expect("process actor")
            .admit()
            .map_err(|e| fail(what, e))?;
        let task = tokio::spawn(async move {
            let _lease = lease;
            exec.capture(request.spec, Some(&cancel)).await
        });
        Ok(async move {
            let _guard = guard;
            let outcome = task
                .await
                .map_err(|e| e.to_string())?
                .map_err(|e| e.to_string())?;
            match outcome {
                ExecOutcome::Completed(done) => Ok(Output::of(
                    &done.stdout,
                    &done.stderr,
                    done.exit.code(),
                    done.exit.signal(),
                    false,
                )),
                ExecOutcome::TimedOut(partial) => Ok(Output::of(
                    &partial.stdout,
                    &partial.stderr,
                    None,
                    None,
                    true,
                )),
                ExecOutcome::Cancelled(_) => Err("rb.Cancelled".to_string()),
            }
        })
    })?;
    ns.set("run", run)?;
    rb_lua::doc::register(
        lua,
        FnDoc::sig(
            "rb.process.run",
            "fun(spec: { cmd: string, args: string[]?, cwd: string?, env: table<string, string>?, env_clear: boolean?, stdin: string?, timeout_ms: integer?, max_output_bytes: integer? }): { code: integer?, signal: integer?, stdout: string, stderr: string, timed_out: boolean, truncated: boolean }",
            "Run a program and wait for it. `timeout_ms` defaults to 60000 and kills the process group when it passes, and so does the end of the callback. A program that exits non-zero is a result, not an error. Needs `process` with the program's name.",
        )
        .capability("process")
        .phase(Phase::Run)
        .is_async()
        .vms(&vms),
    )?;

    let spawner = api.clone();
    let spawn =
        rb_lua::actor::waiting_function(lua, "rb.process.spawn", move |lua, spec: Table| {
            let what = "rb.process.spawn";
            let mut request = spawner.read(lua, what, &spec)?;
            let first = match std::mem::take(&mut request.spec.stdin) {
                StdinSpec::Bytes(bytes) => Some(bytes),
                _ => None,
            };
            request.spec.stdin = StdinSpec::Piped;
            let exec = spawner.exec(lua, what)?;
            let lease = crate::script::actor::ActorLink::of(lua)
                .expect("process actor")
                .admit()
                .map_err(|e| fail(what, e))?;
            Ok(async move {
                let mut handle = exec
                    .spawn(request.spec)
                    .await
                    .map_err(|error| error.to_string())?;
                let control = handle.control();
                let pid = handle.pid();
                let stdout = handle
                    .take_stdout()
                    .unwrap_or_else(|| Box::new(tokio::io::empty()));
                let stderr = handle
                    .take_stderr()
                    .unwrap_or_else(|| Box::new(tokio::io::empty()));
                let mut input = handle.take_stdin();
                let (tx, mut rx) = mpsc::unbounded_channel::<Vec<u8>>();
                if let Some(first) = first {
                    let _ = tx.send(first);
                }
                tokio::spawn(async move {
                    while let Some(bytes) = rx.recv().await {
                        let Some(pipe) = input.as_mut() else { break };
                        if pipe.write_all(&bytes).await.is_err() {
                            break;
                        }
                    }
                    if let Some(mut pipe) = input {
                        let _ = pipe.shutdown().await;
                    }
                });
                let handle = Arc::new(tokio::sync::Mutex::new(handle));
                let observed = handle.clone();
                let observed_control = control.clone();
                tokio::spawn(async move {
                    let _lease = lease;
                    loop {
                        let finished = observed.try_lock().is_ok_and(|mut handle| {
                            match handle.try_wait() {
                                Ok(Some(_)) => true,
                                Ok(None) => false,
                                Err(_) => {
                                    // A backend wait failure is terminal for the
                                    // observer. Do not retain the actor operation
                                    // forever, and stop a group whose state can no
                                    // longer be observed safely.
                                    observed_control.signal(Signal::Kill);
                                    true
                                }
                            }
                        });
                        if finished {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                });
                if let Some(timeout) = request.timeout.filter(|t| !t.is_zero()) {
                    let (control, handle) = (control.clone(), Arc::downgrade(&handle));
                    tokio::spawn(async move {
                        tokio::time::sleep(timeout).await;
                        if let Some(handle) = handle.upgrade() {
                            let done = handle
                                .try_lock()
                                .map(|mut h| h.try_wait().ok().flatten().is_some())
                                .unwrap_or(false);
                            if !done {
                                control.signal(Signal::Kill);
                            }
                        }
                    });
                }
                Ok(Child {
                    pid,
                    control,
                    handle,
                    stdin: Mutex::new(Some(tx)),
                    stdout: read_lines(stdout),
                    stderr: read_lines(stderr),
                })
            })
        })?;
    ns.set("spawn", spawn)?;
    rb_lua::doc::register(
        lua,
        FnDoc::sig(
            "rb.process.spawn",
            "fun(spec: { cmd: string, args: string[]?, cwd: string?, env: table<string, string>?, env_clear: boolean?, stdin: string?, timeout_ms: integer?, max_output_bytes: integer? }): ProcessHandle",
            "Start a program and return a handle: `pid` (the process-group id), `write(data)`, `close_stdin()`, `read_line(stream?)` (waits, `nil` at the end of the stream), `wait()` (waits, returns `{ code, signal }`) and `kill()`. A `timeout_ms` above zero kills the process group when it passes. The handle kills the group when it is collected. Needs `process` with the program's name.",
        )
        .capability("process")
        .phase(Phase::Run)
        .is_async()
        .vms(&vms),
    )?;

    bind(
        lua,
        &ns,
        FnDoc::sig(
            "rb.process.which",
            "fun(name: string): string?",
            "The absolute path of a program found on `PATH`, or `nil`. Runs nothing. The name must pass the `process` capability.",
        )
        .capability("process")
        .vms(&vms),
        |lua, name: String| {
            check_process(lua, &Caller::now(lua), "rb.process.which", &name)?;
            Ok(which(&name))
        },
    )?;

    let read_line = rb_lua::actor::waiting_function(
        lua,
        "ProcessHandle:read_line",
        |_, (child, stream): (AnyUserData, Option<String>)| {
            let what = "ProcessHandle:read_line";
            let (stdout, stderr, _) = child_of(what, &child)?;
            let lines = match stream.as_deref() {
                None | Some("stdout") => stdout,
                Some("stderr") => stderr,
                Some(other) => {
                    return Err(fail(
                        what,
                        format!("stream is {other:?}, expected stdout or stderr"),
                    ));
                }
            };
            Ok(async move { Ok::<_, String>(Line(lines.lock().await.recv().await)) })
        },
    )?;
    lua.set_named_registry_value(READ_LINE_KEY, read_line)?;
    let wait =
        rb_lua::actor::waiting_function(lua, "ProcessHandle:wait", |_, child: AnyUserData| {
            let (_, _, handle) = child_of("ProcessHandle:wait", &child)?;
            Ok(async move {
                let status = handle
                    .lock()
                    .await
                    .wait()
                    .await
                    .map_err(|e| e.to_string())?;
                Ok::<_, String>(Exit(status))
            })
        })?;
    lua.set_named_registry_value(WAIT_KEY, wait)?;
    Ok(())
}
