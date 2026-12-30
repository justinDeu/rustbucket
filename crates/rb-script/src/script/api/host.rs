//! What the session namespaces ask of the daemon that runs the VM.
//!
//! The bindings live in the VM, which is built before the engine that owns
//! the sessions. The engine hands the VM a [`SessionHost`] once the session's
//! runtime exists (`LuaHost::bind_session_host`), and every call finds it
//! through the [`Bridge`] the bindings share.

use futures_util::future::BoxFuture;
use mlua::{IntoLua, Lua};
use rb_schema::hook::NoteSpec;
use rb_schema::ipc::NoticeLevel;
use rb_schema::model::ReasoningEffort;
use rb_schema::session::PluginEntry;
use rb_schema::usage::Usage;
use serde_json::Value;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// What the session's read cache holds of one file.
#[derive(Clone, Debug, PartialEq)]
pub struct ReadFile {
    pub path: String,
    /// Seconds since the epoch.
    pub read_at: f64,
    /// Seconds since the epoch.
    pub mtime: f64,
    pub mtime_ns: i64,
    /// Lowercase hex.
    pub sha256: String,
    pub bytes: u64,
}

/// A status line a plugin asked clients to show (`rb.notify`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Notice {
    pub text: String,
    pub title: Option<String>,
    pub level: NoticeLevel,
    /// Ask clients to raise a notification of the desktop's, if they can.
    pub desktop: bool,
}

/// Which model a completion runs on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ModelChoice {
    /// The `small` tier alias, else the session's model.
    Small,
    Session,
    /// `<provider>/<model>`.
    Named(String),
}

/// One request of `rb.model.complete`: no tools, no history of the session.
#[derive(Clone, Debug)]
pub struct CompleteRequest {
    /// The conversation: user and assistant turns, as text.
    pub messages: Vec<(rb_schema::transcript::Role, String)>,
    pub system: Option<String>,
    pub model: ModelChoice,
    pub max_tokens: u32,
    pub reasoning: Option<ReasoningEffort>,
    pub timeout: Duration,
}

/// What a completion came back with.
#[derive(Clone, Debug, PartialEq)]
pub struct Completed {
    pub text: String,
    pub usage: Usage,
    pub provider: String,
    pub model: String,
    pub cost_usd: Option<f64>,
}

/// What `rb.spawn.run` asks for.
#[derive(Clone, Debug, Default)]
pub struct SpawnRun {
    pub agent: String,
    pub task: String,
    pub cwd: Option<String>,
    pub model: Option<String>,
    pub effort: Option<ReasoningEffort>,
    pub backend: Option<String>,
    pub mode: Option<String>,
    /// The JSON Schema the child's result must follow, when the call asks
    /// for a schema-validated result: the child gets the `submit_result`
    /// tool and the run answers with `{ status, result, ... }`.
    pub output_schema: Option<Value>,
    /// The effective owner of the call, `user` or `plugin:<name>`.
    pub owner: String,
}

/// How a child `rb.spawn.run` started ended.
#[derive(Clone, Debug, PartialEq)]
pub struct SpawnDone {
    pub text: String,
    pub is_error: bool,
    pub child_session_id: String,
    pub agent: String,
    /// The object the child recorded through `submit_result`, when the call
    /// asked for a schema and the child handed one in.
    pub result: Option<Value>,
    /// What a `worktree` child changed in its own copy, when it ran in one:
    /// `{ workspace, files, applied }`. Absent for a shared child.
    pub changes: Option<Value>,
}

impl IntoLua for SpawnDone {
    fn into_lua(self, lua: &Lua) -> mlua::Result<mlua::Value> {
        let table = lua.create_table()?;
        table.set("text", self.text)?;
        table.set("is_error", self.is_error)?;
        table.set("child_session_id", self.child_session_id)?;
        table.set("agent", self.agent)?;
        if let Some(result) = &self.result {
            table.set("result", rb_lua::json::to_lua(lua, result)?)?;
        }
        if let Some(changes) = &self.changes {
            table.set("changes", rb_lua::json::to_lua(lua, changes)?)?;
        }
        Ok(mlua::Value::Table(table))
    }
}

fn unavailable<T: Send + 'static>(what: &str) -> BoxFuture<'static, Result<T, String>> {
    let message = format!("{what} is not available: this host has no engine behind it");
    Box::pin(async move { Err(message) })
}

/// The sessions' side of `rb.session` and `rb.inject`. Calls that only read
/// or change what the store holds in memory are plain functions: a plugin
/// calls them while a turn holds the session's record, so they never wait for
/// a lock the turn may hold. The others wait.
pub trait SessionHost: Send + Sync + 'static {
    /// Run a development operation for `session`, through its permission
    /// gate.
    fn development(
        &self,
        _session: &str,
        _op: crate::development::DevelopmentOp,
    ) -> BoxFuture<'static, Result<rb_schema::ipc::development::DevelopmentStatus, String>> {
        unavailable("rb.development")
    }

    /// The top-level session of the tree `session` belongs to.
    fn root_session(&self, session: &str) -> String;

    /// The plugin entries of `session`, oldest first.
    fn entries(&self, session: &str) -> Vec<PluginEntry>;

    /// Add an entry for `owner`, anchored after the last message.
    fn append(&self, session: &str, owner: &str, kind: &str, data: Value) -> Result<(), String>;

    fn state_get(&self, session: &str, owner: &str, key: &str) -> Option<Value>;

    fn state_set(&self, session: &str, owner: &str, key: &str, value: Value) -> Result<(), String>;

    /// The files the session read or wrote, by path.
    fn read_files(&self, session: &str) -> BoxFuture<'static, Result<Vec<ReadFile>, String>>;

    /// The session's saved transcript as `rb.session.transcript()` returns
    /// it: the header fields and the messages. A turn in progress has not
    /// saved its newest messages yet.
    fn transcript(&self, _session: &str) -> BoxFuture<'static, Result<Value, String>> {
        unavailable("rb.session.transcript")
    }

    /// What the daemon knows that the health checks ask for, as
    /// `rb.diag.host()` returns it: the registered providers and whether each
    /// has a credential (never the credential), the type stubs on
    /// disk, and the build the daemon runs.
    fn health_report(&self, _session: &str) -> BoxFuture<'static, Result<Value, String>> {
        unavailable("rb.diag.host")
    }

    /// Name the session as a plugin would. `Ok(false)` when the user's own
    /// title stands and this one was ignored.
    fn set_title(
        &self,
        session: &str,
        owner: &str,
        text: &str,
    ) -> BoxFuture<'static, Result<bool, String>>;

    /// Cut the session back to its first `keep` messages. The next message
    /// must start a user turn.
    fn rewind(&self, session: &str, keep: usize) -> BoxFuture<'static, Result<(), String>>;

    /// Queue `note` for the session's next provider request, produced by
    /// `source` (`user`, `project`, `plugin:<name>`). With `wake`, an idle
    /// session starts a turn for it.
    fn queue_note(
        &self,
        session: &str,
        source: &str,
        note: NoteSpec,
        wake: bool,
    ) -> Result<(), String>;

    /// Send `payload` of plugin `plugin` to the clients of `session`, and
    /// keep it as the latest one under `name` (plugins A14). A null payload
    /// clears the name. The error says which cap the payload broke.
    fn emit(&self, session: &str, plugin: &str, name: &str, payload: Value) -> Result<(), String>;

    /// Show `notice` to the clients of `session`, produced by `source`
    /// (`user`, `project`, `plugin:<name>`).
    fn notify(&self, _session: &str, _source: &str, _notice: Notice) -> Result<(), String> {
        Err("rb.notify is not available: this host has no engine behind it".to_string())
    }

    /// One completion for `owner`, booked to `session`'s usage.
    fn complete(
        &self,
        _session: &str,
        _owner: &str,
        _request: CompleteRequest,
    ) -> BoxFuture<'static, Result<Completed, String>> {
        unavailable("rb.model.complete")
    }

    /// Whether `session`'s mode keeps the repository's own programs off the
    /// processes a binding starts for it (`rb_tools::git_guard`). A session
    /// that cannot be found says yes.
    fn repo_programs_off(&self, _session: &str) -> bool {
        false
    }

    /// Run a child agent of `session` and wait for it.
    fn spawn_run(
        &self,
        _session: &str,
        _run: SpawnRun,
    ) -> BoxFuture<'static, Result<SpawnDone, String>> {
        unavailable("rb.spawn.run")
    }
    /// Every rule in effect for `session`, as `/permissions` lists it:
    /// `{ mode, default, rules }`.
    fn permission_rules(&self, _session: &str) -> BoxFuture<'static, Result<Value, String>> {
        unavailable("rb.permissions.effective")
    }

    /// Drop the card answer `id` of `session`, and its record in
    /// `state.json`. `Ok(false)` when there was none.
    fn prune_permission_rule(
        &self,
        _session: &str,
        _id: &str,
    ) -> BoxFuture<'static, Result<bool, String>> {
        unavailable("rb.permissions.prune")
    }

    /// The report of `session`'s system prompt, or of the prompt a child of
    /// `agent` would get (plugins 16.7), as JSON.
    fn prompt_report(
        &self,
        session: &str,
        agent: Option<String>,
    ) -> BoxFuture<'static, Result<Value, String>>;
}

/// The one place the bindings find their [`SessionHost`]. A VM no engine
/// bound (the one that only reads providers) answers every call with an
/// error.
#[derive(Default)]
pub struct Bridge {
    host: Mutex<Option<Arc<dyn SessionHost>>>,
}

impl Bridge {
    pub fn bind(&self, host: Arc<dyn SessionHost>) {
        *self.host.lock().unwrap_or_else(|e| e.into_inner()) = Some(host);
    }

    /// The bound host, when there is one.
    pub fn bound(&self) -> Option<Arc<dyn SessionHost>> {
        self.host.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn get(&self, what: &str) -> mlua::Result<Arc<dyn SessionHost>> {
        self.host
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .ok_or_else(|| {
                mlua::Error::RuntimeError(format!("{what}: this VM has no sessions to act on"))
            })
    }
}

/// One row of `rb.sessions.list`: a session the daemon can resume, and
/// whether it has it open.
#[derive(Clone, Debug)]
pub struct ListedSession {
    pub summary: rb_schema::session::SessionSummary,
    pub active: bool,
}

/// What the daemon VM's `rb.sessions` asks of the engine.
pub trait DaemonSessions: Send + Sync + 'static {
    /// The sessions, newest first. `cwd` keeps those that ran in that
    /// directory, `active` those the daemon has open (or does not).
    fn list(
        &self,
        cwd: Option<String>,
        active: Option<bool>,
    ) -> BoxFuture<'static, Result<Vec<ListedSession>, String>>;

    /// One session, `None` when no session has the id.
    fn info(
        &self,
        id: &str,
    ) -> BoxFuture<'static, Result<Option<rb_schema::session::SessionInfo>, String>>;
}

/// The one place the daemon VM's bindings find their [`DaemonSessions`].
#[derive(Default)]
pub struct DaemonBridge {
    host: Mutex<Option<Arc<dyn DaemonSessions>>>,
}

impl DaemonBridge {
    pub fn bind(&self, host: Arc<dyn DaemonSessions>) {
        *self.host.lock().unwrap_or_else(|e| e.into_inner()) = Some(host);
    }

    pub fn get(&self, what: &str) -> mlua::Result<Arc<dyn DaemonSessions>> {
        self.host
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .ok_or_else(|| {
                mlua::Error::RuntimeError(format!("{what}: this VM has no sessions to read"))
            })
    }
}
