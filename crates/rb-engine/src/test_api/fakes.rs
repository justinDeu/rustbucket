//! The fakes of `rb.test` (`lua-api.md` 20.3): processes, an HTTP server and
//! the environment a test's processes see.
//!
//! A fake process runs a Lua function of the spec. The engine's `Exec` calls
//! it from whichever task starts the process, so the call goes to the spec
//! VM's actor, which runs it while the spec waits on the engine.

use crate::script::actor::ActorLink;
use async_trait::async_trait;
use mlua::{Function, Lua};
use rb_lua::actor::Callback;
use rb_lua::attribution::{Owner, Root};
use rb_lua::{CallbackTable, json};
use rb_tools::exec::{
    BoxRead, BoxWrite, ExecBackend, ExecError, ExecWrapper, LocalBackend, ProcessControl,
    ProcessHandle, ProcessSpec, Signal,
};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::process::ExitStatusExt;
use std::process::ExitStatus;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// How long a fake or a route handler may take.
const HANDLER_TIMEOUT: Duration = Duration::from_secs(30);

/// Lua functions of the spec that the engine side calls back: fake processes
/// and HTTP routes.
pub struct SpecCallbacks {
    actor: ActorLink,
    table: Arc<Mutex<CallbackTable>>,
    next: AtomicU64,
}

impl SpecCallbacks {
    pub fn new(actor: ActorLink) -> Arc<Self> {
        Arc::new(Self {
            actor,
            table: Arc::new(Mutex::new(CallbackTable::new())),
            next: AtomicU64::new(1),
        })
    }

    pub fn register(&self, lua: &Lua, function: Function) -> mlua::Result<String> {
        let id = format!("fake-{}", self.next.fetch_add(1, Ordering::Relaxed));
        lock(&self.table).register(lua, id.clone(), function)?;
        Ok(id)
    }

    /// Forget every function: a test is over.
    pub fn clear(&self) {
        let mut table = lock(&self.table);
        let ids: Vec<String> = table.ids().map(str::to_string).collect();
        for id in ids {
            table.remove(&id);
        }
    }

    /// Call function `id` with `arg` as a table and return what it returned.
    pub async fn call(&self, id: &str, arg: Value) -> Result<Value, String> {
        if !lock(&self.table).contains(id) {
            return Err(format!("the fake {id} was removed: its test is over"));
        }
        let spec = Callback {
            label: format!("spec fake {id}"),
            root: Root::new(Owner::User, "spec fake"),
            session: None,
            budget: Duration::from_secs(5),
            exceeded: "the fake ran too long without waiting",
            user_started: false,
        };
        let id = id.to_string();
        let table = self.table.clone();
        self.actor
            .call(
                spec,
                CancellationToken::new(),
                HANDLER_TIMEOUT,
                move |lua| {
                    let function = lock(&table)
                        .function(lua, &id)?
                        .ok_or_else(|| mlua::Error::RuntimeError("the fake is gone".into()))?;
                    let arg = json::to_lua(lua, &arg)?;
                    Ok((function, mlua::MultiValue::from_vec(vec![arg])))
                },
                |_, values| json::from_lua(&rb_lua::actor::first(values)),
            )
            .await
            .map_err(|e| e.to_string())
    }
}

// ---------------------------------------------------------------------------
// Processes
// ---------------------------------------------------------------------------

/// What `rb.test.process` set up in one test.
#[derive(Default)]
pub struct ProcessTable {
    inner: Mutex<ProcessInner>,
}

#[derive(Default)]
struct ProcessInner {
    /// Fake callback ids by program name.
    fakes: BTreeMap<String, String>,
    real: BTreeSet<String>,
}

impl ProcessTable {
    pub fn fake(&self, program: &str, callback: String) {
        lock(&self.inner)
            .fakes
            .insert(program.to_string(), callback);
    }

    pub fn allow_real(&self, programs: &[String]) {
        lock(&self.inner).real.extend(programs.iter().cloned());
    }

    pub fn clear(&self) {
        *lock(&self.inner) = ProcessInner::default();
    }

    /// The fake for `program`, or whether it may run for real, by the program
    /// the spec names and the command a shell is given.
    fn lookup(&self, names: &[String]) -> Lookup {
        let inner = lock(&self.inner);
        for name in names {
            if let Some(id) = inner.fakes.get(name) {
                return Lookup::Fake(id.clone());
            }
        }
        if names.iter().any(|name| inner.real.contains(name)) {
            return Lookup::Real;
        }
        Lookup::Refused
    }
}

enum Lookup {
    Fake(String),
    Real,
    Refused,
}

/// The names a spec can call a process by: its program's file name, and for
/// a shell run with `-c` or `-lc` the first word of the command, since that
/// is the program the model asked for.
fn names_of(spec: &ProcessSpec) -> Vec<String> {
    let program = spec.program.to_string_lossy().to_string();
    let base = std::path::Path::new(&program)
        .file_name()
        .map_or_else(|| program.clone(), |n| n.to_string_lossy().to_string());
    let mut names = Vec::new();
    if matches!(base.as_str(), "sh" | "bash" | "zsh")
        && let Some(command) = shell_command(spec)
        && let Some(word) = command.split_whitespace().next()
    {
        names.push(word.to_string());
    }
    names.push(base);
    names
}

fn shell_command(spec: &ProcessSpec) -> Option<String> {
    let args: Vec<String> = spec
        .args
        .iter()
        .map(|a| a.to_string_lossy().to_string())
        .collect();
    let at = args.iter().position(|a| a == "-c" || a == "-lc")?;
    args.get(at + 1).cloned()
}

/// Starts the fakes a test set up and refuses what it did not fake.
pub struct FakeBackend {
    pub table: Arc<ProcessTable>,
    pub callbacks: Arc<SpecCallbacks>,
}

#[async_trait]
impl ExecBackend for FakeBackend {
    async fn spawn(&self, spec: ProcessSpec) -> Result<Box<dyn ProcessHandle>, ExecError> {
        let names = names_of(&spec);
        match self.table.lookup(&names) {
            Lookup::Real => LocalBackend.spawn(spec).await,
            Lookup::Refused => Err(ExecError::Wrap(format!(
                "the test started {}, which it did not fake. Fake it with \
                 rb.test.process.fake or allow it with rb.test.process.allow_real",
                names.last().map_or("a program", String::as_str)
            ))),
            Lookup::Fake(id) => {
                let env: Map<String, Value> = spec
                    .env
                    .set
                    .iter()
                    .map(|(k, v)| {
                        (
                            k.to_string_lossy().to_string(),
                            Value::String(v.to_string_lossy().to_string()),
                        )
                    })
                    .collect();
                let request = json!({
                    "program": spec.program.to_string_lossy(),
                    "args": spec.args.iter().map(|a| a.to_string_lossy()).collect::<Vec<_>>(),
                    "command": shell_command(&spec),
                    "cwd": spec.cwd.to_string_lossy(),
                    "env": env,
                    "purpose": format!("{:?}", spec.purpose),
                });
                let answer = self
                    .callbacks
                    .call(&id, request)
                    .await
                    .map_err(|e| ExecError::Process(format!("the fake failed: {e}")))?;
                let field = |name: &str| answer.get(name).and_then(Value::as_str).unwrap_or("");
                let code = answer.get("code").and_then(Value::as_i64).unwrap_or(0);
                let delay = answer.get("delay_ms").and_then(Value::as_u64).unwrap_or(0);
                Ok(Box::new(FakeProcess::new(
                    field("stdout").as_bytes().to_vec(),
                    field("stderr").as_bytes().to_vec(),
                    code as i32,
                    Duration::from_millis(delay),
                )))
            }
        }
    }
}

struct FakeControl {
    killed: AtomicBool,
    wake: Notify,
}

impl ProcessControl for FakeControl {
    fn signal(&self, _signal: Signal) {
        self.killed.store(true, Ordering::SeqCst);
        self.wake.notify_waiters();
    }

    fn group_alive(&self) -> bool {
        false
    }
}

/// A process that has its output ready and ends after `delay`.
struct FakeProcess {
    stdout: Option<Vec<u8>>,
    stderr: Option<Vec<u8>>,
    code: i32,
    delay: Duration,
    control: Arc<FakeControl>,
    status: Option<ExitStatus>,
}

impl FakeProcess {
    fn new(stdout: Vec<u8>, stderr: Vec<u8>, code: i32, delay: Duration) -> Self {
        Self {
            stdout: Some(stdout),
            stderr: Some(stderr),
            code,
            delay,
            control: Arc::new(FakeControl {
                killed: AtomicBool::new(false),
                wake: Notify::new(),
            }),
            status: None,
        }
    }
}

#[async_trait]
impl ProcessHandle for FakeProcess {
    fn pid(&self) -> Option<u32> {
        None
    }

    fn control(&self) -> Arc<dyn ProcessControl> {
        self.control.clone()
    }

    fn take_stdin(&mut self) -> Option<BoxWrite> {
        Some(Box::new(tokio::io::sink()))
    }

    fn take_stdout(&mut self) -> Option<BoxRead> {
        self.stdout
            .take()
            .map(|bytes| Box::new(std::io::Cursor::new(bytes)) as BoxRead)
    }

    fn take_stderr(&mut self) -> Option<BoxRead> {
        self.stderr
            .take()
            .map(|bytes| Box::new(std::io::Cursor::new(bytes)) as BoxRead)
    }

    async fn wait(&mut self) -> std::io::Result<ExitStatus> {
        if let Some(status) = self.status {
            return Ok(status);
        }
        let notified = self.control.wake.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        let status = if self.control.killed.load(Ordering::SeqCst) {
            ExitStatus::from_raw(9)
        } else {
            tokio::select! {
                () = tokio::time::sleep(self.delay) => ExitStatus::from_raw((self.code & 0xff) << 8),
                () = notified => ExitStatus::from_raw(9),
            }
        };
        self.status = Some(status);
        Ok(status)
    }

    fn try_wait(&mut self) -> std::io::Result<Option<ExitStatus>> {
        Ok(self.status)
    }
}

/// Sets the variables `rb.test.env.set` named on every process.
#[derive(Default)]
pub struct EnvTable {
    vars: Mutex<BTreeMap<String, Option<String>>>,
}

impl EnvTable {
    pub fn set(&self, name: &str, value: Option<String>) {
        lock(&self.vars).insert(name.to_string(), value);
    }

    pub fn clear(&self) {
        lock(&self.vars).clear();
    }
}

pub struct EnvWrapper(pub Arc<EnvTable>);

impl ExecWrapper for EnvWrapper {
    fn wrap(&self, mut spec: ProcessSpec) -> Result<ProcessSpec, ExecError> {
        for (name, value) in lock(&self.0.vars).iter() {
            match value {
                Some(value) => spec.env.set(name.as_str(), value.as_str()),
                None => {
                    spec.env.set.remove(std::ffi::OsStr::new(name));
                    spec.env.remove.push(name.into());
                }
            }
        }
        Ok(spec)
    }
}

// ---------------------------------------------------------------------------
// HTTP
// ---------------------------------------------------------------------------

/// The servers `rb.test.http.serve` started in one test.
#[derive(Default)]
pub struct HttpServers {
    tasks: Mutex<Vec<tokio::task::JoinHandle<()>>>,
}

impl HttpServers {
    /// Serve `routes` (a route is a path, or `METHOD path`, and the id of the
    /// handler) on a loopback port and return its base URL.
    pub async fn serve(
        &self,
        routes: BTreeMap<String, String>,
        callbacks: Arc<SpecCallbacks>,
    ) -> Result<String, String> {
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .map_err(|e| format!("cannot listen on 127.0.0.1: {e}"))?;
        let base = format!(
            "http://{}",
            listener.local_addr().map_err(|e| e.to_string())?
        );
        let routes = Arc::new(routes);
        let task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                let routes = routes.clone();
                let callbacks = callbacks.clone();
                tokio::spawn(async move {
                    let _ = answer(stream, &routes, &callbacks).await;
                });
            }
        });
        lock(&self.tasks).push(task);
        Ok(base)
    }

    /// Stop every server: a test is over.
    pub fn stop(&self) {
        for task in lock(&self.tasks).drain(..) {
            task.abort();
        }
    }
}

struct Request {
    method: String,
    path: String,
    query: Map<String, Value>,
    headers: Map<String, Value>,
    body: String,
}

/// The largest request a fake server reads.
const MAX_REQUEST: usize = 4 * 1024 * 1024;

async fn read_request(stream: &mut tokio::net::TcpStream) -> std::io::Result<Request> {
    let invalid = |why: &str| std::io::Error::new(std::io::ErrorKind::InvalidData, why.to_string());
    let mut data = Vec::new();
    let mut buf = [0u8; 4096];
    let head_end = loop {
        if let Some(at) = data.windows(4).position(|w| w == b"\r\n\r\n") {
            break at;
        }
        if data.len() > MAX_REQUEST {
            return Err(invalid("the request head is too large"));
        }
        let n = stream.read(&mut buf).await?;
        if n == 0 {
            return Err(invalid("the connection closed in the request head"));
        }
        data.extend_from_slice(&buf[..n]);
    };
    let head = String::from_utf8_lossy(&data[..head_end]).to_string();
    let mut lines = head.lines();
    let first = lines.next().ok_or_else(|| invalid("no request line"))?;
    let mut parts = first.split_whitespace();
    let method = parts
        .next()
        .ok_or_else(|| invalid("no method"))?
        .to_string();
    let target = parts.next().ok_or_else(|| invalid("no target"))?;
    let (path, query_text) = target.split_once('?').unwrap_or((target, ""));
    let mut headers = Map::new();
    let mut length = 0usize;
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            let (name, value) = (name.trim().to_ascii_lowercase(), value.trim().to_string());
            if name == "content-length" {
                length = value.parse().unwrap_or(0);
            }
            headers.insert(name, Value::String(value));
        }
    }
    if length > MAX_REQUEST {
        return Err(invalid("the request body is too large"));
    }
    let mut body = data[head_end + 4..].to_vec();
    while body.len() < length {
        let n = stream.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&buf[..n]);
    }
    body.truncate(length);
    let query = query_text
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            (percent_decode(key), Value::String(percent_decode(value)))
        })
        .collect();
    Ok(Request {
        method,
        path: path.to_string(),
        query,
        headers,
        body: String::from_utf8_lossy(&body).to_string(),
    })
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3])
                    .ok()
                    .and_then(|hex| u8::from_str_radix(hex, 16).ok());
                match hex {
                    Some(byte) => {
                        out.push(byte);
                        i += 2;
                    }
                    None => out.push(b'%'),
                }
            }
            other => out.push(other),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

async fn answer(
    mut stream: tokio::net::TcpStream,
    routes: &BTreeMap<String, String>,
    callbacks: &SpecCallbacks,
) -> std::io::Result<()> {
    let request = read_request(&mut stream).await?;
    let handler = routes
        .get(&format!("{} {}", request.method, request.path))
        .or_else(|| routes.get(&request.path));
    let (status, headers, body) = match handler {
        None => (404, Vec::new(), "no route".to_string()),
        Some(id) => {
            let arg = json!({
                "method": request.method,
                "path": request.path,
                "query": request.query,
                "headers": request.headers,
                "body": request.body,
            });
            match callbacks.call(id, arg).await {
                Ok(reply) => reply_parts(&reply),
                Err(error) => (
                    500,
                    Vec::new(),
                    format!("the route handler failed: {error}"),
                ),
            }
        }
    };
    let mut head = format!("HTTP/1.1 {status} X\r\nConnection: close\r\n");
    for (name, value) in &headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str(&format!("Content-Length: {}\r\n\r\n", body.len()));
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(body.as_bytes()).await?;
    stream.shutdown().await
}

/// `{ status?, headers?, body?, json? }` as the status, headers and body.
fn reply_parts(reply: &Value) -> (u16, Vec<(String, String)>, String) {
    let status = reply
        .get("status")
        .and_then(Value::as_u64)
        .and_then(|s| u16::try_from(s).ok())
        .unwrap_or(200);
    let mut headers: Vec<(String, String)> = reply
        .get("headers")
        .and_then(Value::as_object)
        .map(|map| {
            map.iter()
                .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string())))
                .collect()
        })
        .unwrap_or_default();
    let body = match (reply.get("body"), reply.get("json")) {
        (Some(Value::String(body)), _) => body.clone(),
        (_, Some(value)) => {
            if !headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("content-type"))
            {
                headers.push(("Content-Type".to_string(), "application/json".to_string()));
            }
            value.to_string()
        }
        _ => String::new(),
    };
    (status, headers, body)
}
