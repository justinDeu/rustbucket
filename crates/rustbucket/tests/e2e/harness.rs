//! A reusable end-to-end harness.
//!
//! [`Env`] is one isolated rustbucket installation: a temp config dir whose
//! `init.lua` registers the provider `fake`, a temp data dir, a temp working
//! directory, and a [`WireServer`] that stands in for the model. Both come
//! from `rb-testing`. It runs the real binary as a child process, so a
//! scenario exercises the client, the daemon the client starts, the agent
//! loop and the provider driver.
//!
//! ```ignore
//! let env = Env::new(Script::new().text("hello")).await;
//! let out = env.rb(&["run", "say hi"]).await;
//! assert_eq!(out.code, 0);
//! assert_eq!(out.stdout, "hello\n");
//! ```
//!
//! The child gets a cleared environment: `HOME` is the temp dir, so nothing
//! of the owner's config or keys is read. The daemon the first run starts
//! is stopped when the `Env` drops, killed if it will not stop, and only then
//! are the roots removed: a passing run leaves nothing behind.

#![allow(dead_code)]

pub use rb_testing::wire::{Reply, Script, Wire};

use rb_agent::session::store::SessionStore;
use rb_schema::session::SessionRecord;
use rb_schema::transcript::ContentBlock;
use rb_testing::TestRoots;
use rb_testing::wire::WireServer;
use serde_json::{Value, json};
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::process::{Child, Command};

/// The access token and account of the fake sign-in the Responses kind uses.
pub const FAKE_ACCESS_TOKEN: &str = "fake-access-token";
pub const FAKE_ACCOUNT: &str = "acct_fake";

/// How long any one child process may run before the scenario fails: a
/// backstop for a hang, never a measure of speed. A `plugin test` of the
/// permissions specs passed 60 s when two test runs shared a loaded machine.
pub const CHILD_LIMIT: Duration = rb_testing::HANG_LIMIT;

/// One test per dialect for each scenario function listed. A scenario is
/// written once, as `async fn name(wire: Wire)`, and runs against the
/// chat-completions kind, the Anthropic kind and the Responses kind, so a
/// driver that ignored its `base_url` or parsed its dialect wrong fails.
macro_rules! per_dialect {
    ($($scenario:ident),* $(,)?) => {$(
        mod $scenario {
            #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
            async fn chat_completions() {
                super::$scenario($crate::harness::Wire::OpenAiChat).await
            }

            #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
            async fn anthropic_messages() {
                super::$scenario($crate::harness::Wire::AnthropicMessages).await
            }

            #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
            async fn openai_responses() {
                super::$scenario($crate::harness::Wire::OpenAiResponses).await
            }
        }
    )*};
}
pub(crate) use per_dialect;

/// The messages of a request body, as the dialect names them.
fn request_items(wire: Wire, body: &Value) -> Vec<Value> {
    let key = match wire {
        Wire::OpenAiChat | Wire::AnthropicMessages => "messages",
        Wire::OpenAiResponses => "input",
    };
    body[key].as_array().cloned().unwrap_or_default()
}

/// The ids of the tool calls a request body replays, in order, as the
/// dialect writes them.
pub fn call_ids(wire: Wire, body: &Value) -> Vec<String> {
    let mut ids = Vec::new();
    for item in request_items(wire, body) {
        match wire {
            Wire::OpenAiChat => {
                for call in item["tool_calls"].as_array().into_iter().flatten() {
                    ids.extend(call["id"].as_str().map(str::to_string));
                }
            }
            Wire::AnthropicMessages => {
                for block in item["content"].as_array().into_iter().flatten() {
                    if block["type"] == "tool_use" {
                        ids.extend(block["id"].as_str().map(str::to_string));
                    }
                }
            }
            Wire::OpenAiResponses => {
                if item["type"] == "function_call" {
                    ids.extend(item["call_id"].as_str().map(str::to_string));
                }
            }
        }
    }
    ids
}

/// The ids of the tool calls a request body answers, in order.
pub fn result_ids(wire: Wire, body: &Value) -> Vec<String> {
    let mut ids = Vec::new();
    for item in request_items(wire, body) {
        match wire {
            Wire::OpenAiChat => {
                if item["role"] == "tool" {
                    ids.extend(item["tool_call_id"].as_str().map(str::to_string));
                }
            }
            Wire::AnthropicMessages => {
                for block in item["content"].as_array().into_iter().flatten() {
                    if block["type"] == "tool_result" {
                        ids.extend(block["tool_use_id"].as_str().map(str::to_string));
                    }
                }
            }
            Wire::OpenAiResponses => {
                if item["type"] == "function_call_output" {
                    ids.extend(item["call_id"].as_str().map(str::to_string));
                }
            }
        }
    }
    ids
}

// ---------------------------------------------------------------------------
// An isolated installation and the binary
// ---------------------------------------------------------------------------

/// What a finished child printed and how it ended.
#[derive(Debug)]
pub struct Output {
    /// Exit code, or `None` when a signal ended the process.
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

impl Output {
    /// Stdout as one JSON value (`--output-format json`).
    pub fn json(&self) -> Value {
        serde_json::from_str(self.stdout.trim()).unwrap_or_else(|err| {
            panic!(
                "stdout is not one JSON value: {err}\nstdout: {}\nstderr: {}",
                self.stdout, self.stderr
            )
        })
    }

    /// Stdout as JSON lines (`--output-format stream-json`).
    pub fn lines(&self) -> Vec<Value> {
        self.stdout
            .lines()
            .map(|line| {
                serde_json::from_str(line)
                    .unwrap_or_else(|err| panic!("not a JSON line: {err}\n{line}"))
            })
            .collect()
    }
}

/// One isolated installation with its fake model: [`TestRoots`] plus the
/// binary, which only this package sees. The roots' fields read through
/// `Deref`, as `env.data_dir`.
pub struct Env {
    roots: TestRoots,
    pub server: WireServer,
    pub wire: Wire,
    /// Where this installation's sessions live when a scenario moved them
    /// with `RUSTBUCKET_SESSIONS_DIR`: `None` leaves them under the data
    /// dir, the default.
    pub sessions_dir: Option<std::path::PathBuf>,
}

impl std::ops::Deref for Env {
    type Target = TestRoots;

    fn deref(&self) -> &TestRoots {
        &self.roots
    }
}

impl Env {
    /// An installation whose provider `fake` talks the chat-completions
    /// dialect.
    pub async fn new(script: Script) -> Self {
        Self::with_wire(script, Wire::OpenAiChat).await
    }

    /// An installation whose provider `fake` is of the kind that speaks
    /// `wire`, pointed at the fake server through its `base_url`. The
    /// Responses kind signs in with a fake token record in the data dir.
    pub async fn with_wire(script: Script, wire: Wire) -> Self {
        let roots = TestRoots::new();
        let server = WireServer::start(script).await;
        let (kind, auth) = match wire {
            Wire::OpenAiChat => ("openai-compat", r#"api_key_env = "RB_FAKE_KEY","#),
            Wire::AnthropicMessages => ("anthropic", r#"api_key_env = "RB_FAKE_KEY","#),
            Wire::OpenAiResponses => ("openai-codex", "auth = rb.auth.oauth(),"),
        };
        std::fs::write(
            roots.config_dir.join("init.lua"),
            format!(
                r#"rb.providers.add({{
  name = "fake",
  kind = "{kind}",
  base_url = "{}",
  {auth}
  default_model = "fake-1",
  models = {{ "fake-1" }},
}})
"#,
                server.base_url(wire)
            ),
        )
        .expect("write init.lua");
        if wire == Wire::OpenAiResponses {
            std::fs::create_dir_all(&roots.data_dir).expect("create the data dir");
            // The login of the provider `fake`, keyed by its name.
            std::fs::write(
                roots.data_dir.join("secrets.json"),
                json!({"providers": {"fake": {
                    "type": "oauth",
                    "refresh": "fake-refresh",
                    "access": FAKE_ACCESS_TOKEN,
                    "expires": 4_000_000_000_u64,
                    "account_id": FAKE_ACCOUNT,
                }}})
                .to_string(),
            )
            .expect("write the fake token record");
        }
        Self {
            roots,
            server,
            wire,
            sessions_dir: None,
        }
    }

    /// Add to the config's `init.lua`, for scenarios that change the
    /// permission rules or modes. What it changes of the plugins' modes
    /// applies once they have loaded.
    pub fn append_init_lua(&self, lua: &str) {
        self.append_user_init(lua);
    }

    /// Add to the config's `init.lua` itself, which runs before the
    /// plugins: the place for a spec.
    pub fn append_user_init(&self, lua: &str) {
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.config_dir.join("init.lua"))
            .expect("open init.lua");
        writeln!(file, "{lua}").expect("append init.lua");
    }

    pub fn write_file(&self, name: &str, text: &str) {
        let path = self.work_dir.join(name);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create dir");
        }
        std::fs::write(path, text).expect("write file");
    }

    /// The binary with this installation's environment, run from the work
    /// directory with stdin closed, so a run never waits for input.
    pub fn command(&self, args: &[&str]) -> Command {
        self.command_at(Path::new(env!("CARGO_BIN_EXE_rustbucket")), args)
    }

    /// [`Env::command`] of another copy of the binary: one a scenario
    /// installed, to update or roll back.
    pub fn command_at(&self, program: &Path, args: &[&str]) -> Command {
        let mut cmd = Command::new(program);
        cmd.args(args)
            .current_dir(&self.work_dir)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", self.work_dir.parent().expect("temp root"))
            .env("RUSTBUCKET_DATA_DIR", &self.data_dir)
            .env("RUSTBUCKET_CACHE_DIR", &self.cache_dir)
            .env("RUSTBUCKET_CONFIG_DIR", &self.config_dir)
            .env("RUSTBUCKET_PROVIDER", "fake")
            .env("RUSTBUCKET_MODEL", "fake-1")
            .env("RUSTBUCKET_MAX_RETRIES", "0")
            .env("RUSTBUCKET_DISABLE_MODELS_FETCH", "1")
            .env("RB_FAKE_KEY", "test-key")
            .stdin(Stdio::null());
        // The daemon a run starts inherits this environment, so it reads the
        // sessions from the same directory the client does.
        if let Some(dir) = &self.sessions_dir {
            cmd.env("RUSTBUCKET_SESSIONS_DIR", dir);
        }
        cmd.stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        cmd
    }

    /// Run the binary to completion.
    pub async fn rb(&self, args: &[&str]) -> Output {
        collect(self.command(args).spawn().expect("spawn rustbucket")).await
    }

    /// Start the binary and hand back the child, for scenarios that signal it.
    pub fn spawn(&self, args: &[&str]) -> Child {
        self.command(args).spawn().expect("spawn rustbucket")
    }

    /// Like [`Env::spawn`], with the child leading a process group of its
    /// own, as a job in an interactive shell does. A terminal's Ctrl-C and
    /// GNU `timeout` signal that whole group.
    pub fn spawn_in_group(&self, args: &[&str]) -> Child {
        self.command(args)
            .process_group(0)
            .spawn()
            .expect("spawn rustbucket")
    }
}

impl Env {
    /// Start `rustbucket server` for this installation, in a process group of its
    /// own, and wait until its socket accepts. Scenarios that drive the
    /// daemon through [`Holder`] start it this way.
    pub async fn serve(&self) -> Child {
        let child = self
            .command(&["server"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
            .expect("spawn rustbucket server");
        let socket = self.data_dir.join("rustbucket.sock");
        let deadline = tokio::time::Instant::now() + CHILD_LIMIT;
        while tokio::net::UnixStream::connect(&socket).await.is_err() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the daemon never accepted on {}",
                socket.display()
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        child
    }

    /// Stop the daemon [`Env::serve`] started, through `server kill`, and
    /// wait for it to exit.
    pub async fn stop(&self, daemon: Child) {
        let out = self.rb(&["server", "kill"]).await;
        assert_eq!(out.code, Some(0), "server kill: {}", out.stderr);
        collect(daemon).await;
    }

    /// Stop the daemon [`Env::serve`] started while clients are attached to
    /// it, through `server kill --force`, and wait for it to exit.
    pub async fn stop_with_clients(&self, daemon: Child) {
        let out = self.rb(&["server", "kill", "--force"]).await;
        assert_eq!(out.code, Some(0), "server kill --force: {}", out.stderr);
        collect(daemon).await;
    }

    /// Where this installation's daemon keeps its files, as a client that
    /// supervises it names them.
    pub fn daemon_paths(&self) -> rb_client::daemon::DaemonPaths {
        let logs = self.data_dir.join("logs");
        rb_client::daemon::DaemonPaths {
            data_dir: self.data_dir.clone(),
            socket_path: self.data_dir.join("rustbucket.sock"),
            pid_path: self.data_dir.join("rustbucket.pid"),
            lock_path: self.data_dir.join("rustbucket.lock"),
            log_path: logs.join("rustbucket.log"),
            stderr_path: logs.join("daemon-stderr.log"),
        }
    }

    /// The launcher a supervising client starts this installation's daemon
    /// with: the binary's `server`, in the same isolated environment as
    /// [`Env::command`].
    pub fn daemon_launcher(&self) -> rb_client::daemon::DaemonLauncher {
        let launcher =
            rb_client::daemon::DaemonLauncher::new(env!("CARGO_BIN_EXE_rustbucket"), ["server"])
                .env("HOME", self.work_dir.parent().expect("temp root"))
                .env("RUSTBUCKET_DATA_DIR", &self.data_dir)
                .env("RUSTBUCKET_CACHE_DIR", &self.cache_dir)
                .env("RUSTBUCKET_CONFIG_DIR", &self.config_dir)
                .env("RUSTBUCKET_PROVIDER", "fake")
                .env("RUSTBUCKET_MODEL", "fake-1")
                .env("RUSTBUCKET_MAX_RETRIES", "0")
                .env("RUSTBUCKET_DISABLE_MODELS_FETCH", "1")
                .env("RB_FAKE_KEY", "test-key")
                .cwd(&self.work_dir);
        match &self.sessions_dir {
            Some(dir) => launcher.env("RUSTBUCKET_SESSIONS_DIR", dir),
            None => launcher,
        }
    }

    /// The session store of this installation: the sessions dir a scenario
    /// set, else the one under the data dir.
    pub fn store(&self) -> SessionStore {
        SessionStore::new(
            self.sessions_dir
                .clone()
                .unwrap_or_else(|| self.data_dir.join("sessions")),
        )
    }
}

/// The ids of `tool_use` blocks that no later `tool_result` answers. A
/// session with one is broken: the next request would be refused.
pub fn open_tool_uses(record: &SessionRecord) -> Vec<String> {
    let mut open = Vec::new();
    for message in &record.messages {
        for block in &message.content {
            match block {
                ContentBlock::ToolUse { id, .. } => open.push(id.clone()),
                ContentBlock::ToolResult { tool_use_id, .. } => open.retain(|id| id != tool_use_id),
                _ => {}
            }
        }
    }
    open
}

impl Drop for Env {
    fn drop(&mut self) {
        // The first run started a daemon that outlives it. Stop it, wait for
        // it to exit and kill it if it does not, so the roots are removed
        // under nothing that still runs and no daemon outlives its test.
        let _ = std::process::Command::new(env!("CARGO_BIN_EXE_rustbucket"))
            .args(["server", "kill", "--force"])
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", self.work_dir.parent().unwrap_or(Path::new("/")))
            .env("RUSTBUCKET_DATA_DIR", &self.data_dir)
            .env("RUSTBUCKET_CACHE_DIR", &self.cache_dir)
            .env("RUSTBUCKET_CONFIG_DIR", &self.config_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        if !wait_for_no_daemon(&self.data_dir, DAEMON_EXIT_LIMIT) {
            for pid in daemon_pids(&self.data_dir) {
                // SAFETY: `kill` only sends a signal to a daemon this test
                // started, found by its data directory.
                unsafe { libc::kill(pid, libc::SIGKILL) };
            }
            wait_for_no_daemon(&self.data_dir, DAEMON_EXIT_LIMIT);
        }
    }
}

/// How long a daemon gets to exit after `server kill --force`, and again
/// after SIGKILL.
const DAEMON_EXIT_LIMIT: Duration = Duration::from_secs(5);

/// Block until no daemon runs on `data_dir`. False when one still does after
/// `limit`.
fn wait_for_no_daemon(data_dir: &Path, limit: Duration) -> bool {
    let deadline = std::time::Instant::now() + limit;
    while !daemon_pids(data_dir).is_empty() {
        if std::time::Instant::now() >= deadline {
            return false;
        }
        #[expect(
            clippy::disallowed_methods,
            reason = "ratchet: a test sleeps instead of waiting on a signal"
        )]
        std::thread::sleep(Duration::from_millis(20));
    }
    true
}

/// A second client of the daemon, speaking the NDJSON protocol over the
/// socket by hand. It holds a session the way the TUI does, so a scenario
/// can check what another process does to it. It reads what the daemon
/// sends as the protocol 1 events each message stands for.
pub struct Holder {
    reader: tokio::io::BufReader<tokio::net::unix::OwnedReadHalf>,
    writer: tokio::net::unix::OwnedWriteHalf,
    next_id: u64,
    pending: std::collections::VecDeque<(String, Value)>,
    /// What [`Holder::until`] read past while it waited for its event, in
    /// the order they arrived. A reply does not hold the stream back: a
    /// session's events (a plugin's payload among them) can reach the client
    /// before the reply does, and a client that waits for a reply still
    /// receives them. [`Holder::take_skipped`] and [`Holder::drain`] hand
    /// them back.
    skipped: std::collections::VecDeque<(String, Value)>,
    /// What the daemon answered the hello with.
    pub welcome: Value,
}

impl Holder {
    /// Connect to the daemon of `env` and say hello. A run must have
    /// started it.
    pub async fn connect(env: &Env) -> Self {
        Self::connect_as(env, None).await
    }

    /// [`Holder::connect`] saying in the hello what kind of client this is:
    /// `tui`, `headless` or `client`. `None` leaves it out, as a client that
    /// predates the field does.
    pub async fn connect_as(env: &Env, kind: Option<&str>) -> Self {
        Self::connect_socket(&env.data_dir.join("rustbucket.sock"), kind).await
    }

    /// [`Holder::connect_as`] on `path`: the daemon's socket, or a scripted
    /// stand-in a test drives by hand.
    pub async fn connect_socket(path: &Path, kind: Option<&str>) -> Self {
        use tokio::io::AsyncBufReadExt;
        let stream = tokio::net::UnixStream::connect(path)
            .await
            .expect("connect to the daemon");
        let (read, writer) = stream.into_split();
        let mut holder = Self {
            reader: tokio::io::BufReader::new(read),
            writer,
            next_id: 0,
            pending: Default::default(),
            skipped: Default::default(),
            welcome: Value::Null,
        };
        let mut hello = json!({
            "kind": "hello",
            "protocol": rb_ipc::PROTOCOL_VERSION,
            "client": "e2e",
        });
        if let Some(kind) = kind {
            hello["client_kind"] = json!(kind);
        }
        holder.write(hello).await;
        let mut welcome = String::new();
        holder
            .reader
            .read_line(&mut welcome)
            .await
            .expect("read the welcome");
        let welcome: Value = serde_json::from_str(&welcome).expect("the welcome is JSON");
        assert_eq!(welcome["kind"], "welcome", "{welcome}");
        holder.welcome = welcome;
        holder
    }

    /// Hang up and wait until the daemon is done with this connection: it
    /// closed the sessions the connection held, ended their turns and
    /// closed the socket. A plain drop returns at once, and a `server kill`
    /// right after it can find the turn and the client still there.
    pub async fn leave(self) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let Self {
            mut reader,
            mut writer,
            ..
        } = self;
        writer.shutdown().await.expect("hang up");
        let mut rest = Vec::new();
        tokio::time::timeout(CHILD_LIMIT, reader.read_to_end(&mut rest))
            .await
            .expect("the daemon never closed the connection")
            .expect("read to the end");
    }

    /// Open `resume` (or a new session) and keep it open. Returns the id.
    pub async fn open(env: &Env, resume: Option<&str>) -> (Self, String) {
        Self::open_with(env, resume, json!({})).await
    }

    /// [`Holder::open`] with more fields of the `OpenSession` request, such
    /// as `plugin_dirs`.
    pub async fn open_with(env: &Env, resume: Option<&str>, extra: Value) -> (Self, String) {
        Self::open_as(env, None, resume, extra).await
    }

    /// [`Holder::open_with`] as a client of the given kind.
    pub async fn open_as(
        env: &Env,
        kind: Option<&str>,
        resume: Option<&str>,
        extra: Value,
    ) -> (Self, String) {
        let mut holder = Self::connect_as(env, kind).await;
        let mut request = json!({
            "resume": resume,
            "provider": "fake",
            "model": "fake-1",
            "cwd": env.work_dir,
        });
        for (key, value) in extra.as_object().expect("an object") {
            request[key] = value.clone();
        }
        holder.send(json!({ "OpenSession": request })).await;
        let opened = holder.until("SessionOpened").await;
        let id = opened["session_id"]
            .as_str()
            .expect("session id")
            .to_string();
        (holder, id)
    }

    async fn write(&mut self, message: Value) {
        let mut line = message.to_string();
        line.push('\n');
        self.writer
            .write_all(line.as_bytes())
            .await
            .expect("write a message");
    }

    /// Send `request`, a `ClientRequest` as JSON.
    pub async fn send(&mut self, request: Value) {
        self.next_id += 1;
        let id = self.next_id;
        self.write(json!({ "kind": "request", "id": id, "request": request }))
            .await;
    }

    /// The next event as `(variant name, body)`, or `None` when nothing
    /// came within `wait`.
    pub async fn next(&mut self, wait: Duration) -> Option<(String, Value)> {
        use tokio::io::AsyncBufReadExt;
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            if let Some(event) = self.pending.pop_front() {
                return Some(event);
            }
            let mut line = String::new();
            let n = tokio::time::timeout_at(deadline, self.reader.read_line(&mut line))
                .await
                .ok()?
                .expect("read a message");
            assert!(n > 0, "the daemon closed the connection");
            let message: rb_ipc::ServerMessage =
                serde_json::from_str(&line).expect("a message the daemon sends");
            for event in message.to_server_events() {
                let event = serde_json::to_value(&event).expect("an event is JSON");
                self.pending.push_back(match event {
                    Value::String(name) => (name, Value::Null),
                    Value::Object(map) => map.into_iter().next().expect("one variant"),
                    other => panic!("unexpected event {other}"),
                });
            }
        }
    }

    /// Read until the event `name`, and return its body. What it reads past
    /// on the way is kept ([`Holder::skipped`]), not dropped: the events
    /// belong to the client as much as the reply does.
    pub async fn until(&mut self, name: &str) -> Value {
        loop {
            let (got, body) = self
                .next(CHILD_LIMIT)
                .await
                .unwrap_or_else(|| panic!("no {name} event arrived"));
            if got == name {
                return body;
            }
            self.skipped.push_back((got, body));
        }
    }

    /// What [`Holder::until`] read past, oldest first, taking it.
    pub fn take_skipped(&mut self) -> Vec<(String, Value)> {
        self.skipped.drain(..).collect()
    }

    /// Every event that arrives until the connection is quiet for `quiet`,
    /// with what an earlier [`Holder::until`] read past in front, oldest
    /// first: a quiet window that starts after a reply still holds what the
    /// stream pushed around it.
    pub async fn drain(&mut self, quiet: Duration) -> Vec<(String, Value)> {
        let mut events = self.take_skipped();
        while let Some(event) = self.next(quiet).await {
            events.push(event);
        }
        events
    }

    /// Ask for the session's status: `(live, held)`.
    pub async fn status(&mut self, session_id: &str) -> (bool, bool) {
        let body = self.status_body(session_id).await;
        (
            body["live"].as_bool().expect("live"),
            body["held"].as_bool().expect("held"),
        )
    }

    /// Whether the daemon reports work running for the session.
    pub async fn busy(&mut self, session_id: &str) -> bool {
        let body = self.status_body(session_id).await;
        body["busy"].as_bool().expect("busy")
    }

    async fn status_body(&mut self, session_id: &str) -> Value {
        self.send(json!({"GetSessionStatus": {"session_id": session_id}}))
            .await;
        self.until("SessionStatus").await
    }
}

/// How many `rustbucket server` daemons run on this installation's data dir.
/// Reads `/proc`, so Linux only.
pub fn daemon_count(env: &Env) -> usize {
    daemon_pids(&env.data_dir).len()
}

/// The pids of the `rustbucket server` daemons whose `RUSTBUCKET_DATA_DIR` is
/// `data_dir`. A process that exited and awaits its parent has an empty
/// command line and does not count.
pub fn daemon_pids(data_dir: &Path) -> Vec<libc::pid_t> {
    let wanted = format!("RUSTBUCKET_DATA_DIR={}", data_dir.display());
    let Ok(procs) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    procs
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let pid: libc::pid_t = entry.file_name().to_string_lossy().parse().ok()?;
            let cmdline = std::fs::read(entry.path().join("cmdline")).unwrap_or_default();
            let mut args = cmdline.split(|b| *b == 0);
            let is_server = args.next().is_some_and(|exe| exe.ends_with(b"/rustbucket"))
                && matches!(args.next(), Some(b"server"));
            if !is_server {
                return None;
            }
            let environ = std::fs::read(entry.path().join("environ")).unwrap_or_default();
            environ
                .split(|b| *b == 0)
                .any(|var| var == wanted.as_bytes())
                .then_some(pid)
        })
        .collect()
}

/// Wait for `child` and gather its output, failing the scenario after
/// [`CHILD_LIMIT`].
pub async fn collect(child: Child) -> Output {
    let out = tokio::time::timeout(CHILD_LIMIT, child.wait_with_output())
        .await
        .expect("the child did not finish in time")
        .expect("wait for the child");
    Output {
        code: out.status.code(),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}

/// Send `signal` to a running child.
pub fn signal(child: &Child, signal: i32) {
    let pid = child.id().expect("the child is running");
    // SAFETY: `kill` only sends a signal to a process this test started.
    let rc = unsafe { libc::kill(pid as libc::pid_t, signal) };
    assert_eq!(rc, 0, "kill({pid}, {signal}) failed");
}

/// Send `signal` to the process group `child` leads.
pub fn signal_group(child: &Child, signal: i32) {
    let pid = child.id().expect("the child is running");
    // SAFETY: `kill` with a negative pid signals the group this test made.
    let rc = unsafe { libc::kill(-(pid as libc::pid_t), signal) };
    assert_eq!(rc, 0, "kill(-{pid}, {signal}) failed");
}
