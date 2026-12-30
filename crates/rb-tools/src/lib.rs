//! The `Tool` trait and the built-in tools, `Exec` for the processes they
//! start, path scope and the permission engine.

pub mod builtin;
pub mod diagrams;
pub mod edit_file;
pub mod exec;
#[cfg(target_os = "linux")]
pub mod exec_supervisor;
mod file_support;
pub mod frontmatter;
pub mod gate;
pub mod git_guard;
pub mod git_status;
pub mod glob;
pub mod grep;
pub mod jobs;
pub mod limits;
pub mod live_output;
pub mod locked_paths;
pub mod page_summary;
pub mod permissions;
pub mod plan;
pub mod process_limits;
pub mod project_worktree;
#[cfg(test)]
mod props_tests;
pub mod read_file;
pub mod reflink;
pub mod registry;
pub mod schema_check;
pub mod scope;
mod search;
pub mod shell;
pub mod skills;
pub mod snapshots;
pub mod use_skill;
pub mod web_fetch;
pub mod web_search;
pub mod workspace;
pub mod write_file;

use anyhow::{Result, anyhow};
use async_trait::async_trait;
use std::any::{Any, TypeId};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

// The tool descriptors live in `rb_schema`: providers send them and the
// permission engine reads them, neither of which needs the tools themselves.
pub use gate::{AllowAll, AskInfo, AskOrigin, GateCall, GateContext, GateDecision, ToolGate};
pub use rb_schema::tool::{
    Concurrency, PermissionParamSpec, ToolCategory, ToolDescriptor, ToolEffect, ToolPermissionSpec,
};
pub use registry::{ToolRegistry, ToolSet};

/// What the session knows of a file it read or wrote: when, the modification
/// time at that point, how long the content was and its SHA-256. The edit and
/// write tools judge the file by the digest, and `rb.session.read_files`
/// shows the record to plugins.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReadRecord {
    /// When the session read or last wrote the file.
    pub read_at: SystemTime,
    pub mtime: SystemTime,
    /// Length of the content in bytes.
    pub bytes: u64,
    /// SHA-256 of the content.
    pub sha256: [u8; 32],
}

impl ReadRecord {
    /// The record of `bytes`, which a file with this `mtime` held just now.
    pub(crate) fn of(mtime: SystemTime, bytes: &[u8]) -> Self {
        Self {
            read_at: SystemTime::now(),
            mtime,
            bytes: bytes.len() as u64,
            sha256: file_support::digest(bytes),
        }
    }
}

/// Shared read cache: maps canonical path to what the session saw of the
/// file at its last read or write.
///
/// `ReadFileTool` inserts entries. `EditFileTool` compares them with the
/// file to tell the model it changed, and `WriteFileTool` consults them
/// before overwriting an existing file. One per session, in the session's
/// [`ToolState`].
pub type ReadCache = Arc<Mutex<HashMap<PathBuf, ReadRecord>>>;

/// Values a tool reads from its call that are not arguments: per-session
/// state such as the read cache, and host data such as the job registry.
/// Keyed by type, at most one value per type.
///
/// Cloning shares the values, so a host keeps one per session and hands a
/// clone to every call. A value that changes during the session (the read
/// cache) has its own lock inside.
#[derive(Clone, Default)]
pub struct ToolState {
    slots: HashMap<TypeId, Arc<dyn Any + Send + Sync>>,
}

impl ToolState {
    /// A state with nothing in it.
    pub fn new() -> Self {
        Self::default()
    }

    /// A fresh state for one session, holding what the built-in tools keep
    /// per session: the read cache, the skills already loaded and the pages
    /// fetched.
    pub fn for_session() -> Self {
        let mut state = Self::new();
        state.insert(ReadCache::default());
        state.insert(edit_file::ApprovalEdits::default());
        state.insert(use_skill::LoadedSkills::default());
        state.insert(web_fetch::WebCache::default());
        state
    }

    /// Put `value` in its type's slot, replacing what was there.
    pub fn insert<T: Send + Sync + 'static>(&mut self, value: T) {
        self.slots.insert(TypeId::of::<T>(), Arc::new(value));
    }

    /// The value in `T`'s slot.
    pub fn get<T: Send + Sync + 'static>(&self) -> Option<&T> {
        self.slots
            .get(&TypeId::of::<T>())
            .and_then(|value| value.downcast_ref::<T>())
    }

    /// The compiled read deny list the host put in the state, if any. The
    /// directory walks of the file tools skip what it covers.
    pub fn read_deny(&self) -> Option<Arc<permissions::ReadDeny>> {
        self.get::<Arc<permissions::ReadDeny>>().cloned()
    }

    /// The session's read cache, or a fresh one for a caller whose state
    /// holds none: to that caller nothing was read before.
    pub(crate) fn read_cache(&self) -> ReadCache {
        self.get::<ReadCache>().cloned().unwrap_or_default()
    }

    /// Forget what the conversation no longer holds: the files the model
    /// read and the skills it loaded. After a rewind its context lacks both,
    /// so a file read earlier must be read again before it can be written,
    /// and a skill loaded earlier can be loaded again.
    pub async fn forget_context(&self) {
        if let Some(cache) = self.get::<ReadCache>() {
            cache.lock().await.clear();
        }
        if let Some(skills) = self.get::<use_skill::LoadedSkills>() {
            skills.clear().await;
        }
    }
}

/// Per-call execution context the agent loop hands to a tool.
#[derive(Clone)]
pub struct ToolContext {
    /// The session the call belongs to.
    pub session_id: String,
    /// The id the model gave the call.
    pub tool_use_id: String,
    /// The name of the agent definition the session runs as, for a child
    /// agent.
    pub agent: Option<String>,
    /// Session working directory. Relative paths resolve against it.
    pub cwd: PathBuf,
    /// The directories the file tools may use besides `cwd`: the session's
    /// workspace roots, the tool-output spill directory, and the directories
    /// the permission layer settled for this call.
    pub roots: scope::ScopeRoots,
    /// The turn's cancel token, when the caller has one. A tool that can run
    /// long watches it, stops, and returns what it has so far.
    pub cancel: Option<CancellationToken>,
    /// Receives live output of a long call. `None` streams nothing.
    pub progress: Option<live_output::DeltaSink>,
    /// Where the call's processes start. Every process a tool runs goes
    /// through it, so a wrapper the host added sees them.
    pub exec: exec::Exec,
    /// The session's state and the host's data for this call.
    pub state: ToolState,
}

impl ToolContext {
    /// Context for a caller that has only a working directory: no session,
    /// no cancel token, no access outside `cwd`, and a fresh session state.
    pub fn new(cwd: impl Into<PathBuf>) -> Self {
        let cwd = cwd.into();
        Self {
            session_id: String::new(),
            tool_use_id: String::new(),
            agent: None,
            roots: scope::ScopeRoots::new(&cwd, &[], None),
            cwd,
            cancel: None,
            progress: None,
            exec: exec::Exec::local(),
            state: ToolState::for_session(),
        }
    }
}

/// What a tool call produced. A failure the model should read is a value
/// with `is_error` set, never an `Err`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolOutput {
    /// What the model reads.
    pub text: String,
    pub is_error: bool,
    /// What the UI draws beside the text: a JSON payload for the tool's
    /// renderer, never sent to the model. File edits put
    /// `{"diff": [FileDiff, ...]}` here.
    pub display: Option<serde_json::Value>,
    /// Pictures the tool returns beside its text: the bytes of a file or an
    /// MCP result, not yet stored or downsized. The host that records the
    /// result ingests each into the session's blob store.
    pub images: Vec<ToolImage>,
    /// The turn ends once this batch of tool results is recorded, without one
    /// more provider request. `submit_result` sets it after the child agent
    /// handed in its schema-validated result: the model has nothing left to
    /// say, and asking it would only spend a request.
    pub stop_turn: bool,
    /// The turn parks on this call once its batch is recorded: it makes no
    /// further request until the host writes the call's real result and
    /// continues it. `selfdev_reload` parks its turn across a daemon swap.
    /// Implies [`ToolOutput::stop_turn`].
    pub park: bool,
}

/// An image a tool hands the host, as the bytes it found.
#[derive(Clone, PartialEq, Eq)]
pub struct ToolImage {
    /// What the model and the user call it: the path of a file.
    pub name: Option<String>,
    pub media_type: String,
    pub data: Vec<u8>,
}

impl std::fmt::Debug for ToolImage {
    // Never the bytes: an output is logged and asserted on.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "ToolImage({:?}, {}, {} bytes)",
            self.name,
            self.media_type,
            self.data.len()
        )
    }
}

impl ToolOutput {
    pub fn ok(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            is_error: false,
            display: None,
            images: Vec::new(),
            stop_turn: false,
            park: false,
        }
    }

    pub fn error(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            is_error: true,
            display: None,
            images: Vec::new(),
            stop_turn: false,
            park: false,
        }
    }

    /// The same output with a payload for the UI.
    pub fn with_display(mut self, display: serde_json::Value) -> Self {
        self.display = Some(display);
        self
    }

    /// The same output, ending the turn once this batch of results is
    /// recorded ([`ToolOutput::stop_turn`]).
    pub fn stopping_turn(mut self) -> Self {
        self.stop_turn = true;
        self
    }

    /// The same output, parking the turn on this call once its batch is
    /// recorded ([`ToolOutput::park`]).
    pub fn parking_turn(mut self) -> Self {
        self.stop_turn = true;
        self.park = true;
        self
    }

    /// The text as `Ok` or, for an error, as `Err`.
    pub fn into_result(self) -> Result<String> {
        if self.is_error {
            Err(anyhow!(self.text))
        } else {
            Ok(self.text)
        }
    }
}

impl From<Result<String>> for ToolOutput {
    fn from(result: Result<String>) -> Self {
        match result {
            Ok(text) => Self::ok(text),
            Err(e) => Self::error(e.to_string()),
        }
    }
}

#[async_trait]
pub trait Tool: Send + Sync {
    fn descriptor(&self) -> &ToolDescriptor;

    /// Execute the tool. All tools resolve paths against `ctx.cwd`, never
    /// `std::env::current_dir()`, and reach outside it only through
    /// `ctx.roots`.
    async fn run(&self, input: serde_json::Value, ctx: &ToolContext) -> ToolOutput;

    /// Bring a call's arguments to the form the descriptor declares, before
    /// anything else reads them: the permission layer, the preview and the
    /// transcript all see the result. A tool that accepts an alias for a
    /// parameter renames it here. Default: no change.
    fn normalize_input(&self, _input: &mut serde_json::Value) {}

    /// Check a call's arguments against what the tool takes, before the
    /// permission layer sees the call. The error is the result the model
    /// reads. A tool whose descriptor is not a promise about its input (the
    /// built-ins take aliases and clean up their own input) leaves this alone.
    /// Default: every input is valid.
    fn validate_input(&self, _input: &serde_json::Value) -> Result<(), String> {
        Ok(())
    }

    /// The descriptor the permission layer and the hooks judge call
    /// `call_id` by, for a tool whose permission facts depend on the input:
    /// the command line a process tool runs when a function makes its
    /// arguments. `Ok(None)` means [`Tool::descriptor`]. The call has passed
    /// [`Tool::validate_input`].
    ///
    /// The host asks more than once for one call (the gate, the hooks), and
    /// the call must run what the gate judged: a tool that works its answer
    /// out answers the same for the same `call_id` and input, and runs what it
    /// answered. `Err` is a call that cannot be judged, and so does not run:
    /// the text is the result the model reads.
    async fn descriptor_for(
        &self,
        _call_id: &str,
        _input: &serde_json::Value,
    ) -> Result<Option<ToolDescriptor>, String> {
        Ok(None)
    }

    /// Read-only preview of what `run(args, cwd)` would produce, used by the
    /// transcript renderer to show a diff (or other formatted summary)
    /// before approval. Implementations must not mutate state and must
    /// return `None` for any input that would error so the approval UI
    /// shows nothing rather than a confusing partial render. Default:
    /// no preview.
    fn preview(&self, _args: &serde_json::Value, _cwd: &Path) -> Option<String> {
        None
    }

    /// [`Tool::preview`] with the call's context, for a tool whose preview
    /// reads a file the session may reach outside `cwd`. The default forwards
    /// to `preview` with the context's `cwd`.
    fn preview_with_context(&self, args: &serde_json::Value, ctx: &ToolContext) -> Option<String> {
        self.preview(args, &ctx.cwd)
    }

    /// The answers an approval card of this tool offers in place of approve
    /// once, for the session and for the project, the first as the default. A tool whose
    /// approval means more than yes or no lists them. Default: none.
    fn approval_choices(&self) -> Vec<rb_schema::approval::ApprovalChoiceOption> {
        Vec::new()
    }
}

#[cfg(test)]
pub(crate) mod test_util {
    use super::{ToolContext, ToolState};
    use std::path::PathBuf;

    /// A context in `cwd` that shares `state`, as the calls of one session
    /// do.
    pub(crate) fn in_session(cwd: impl Into<PathBuf>, state: &ToolState) -> ToolContext {
        ToolContext {
            state: state.clone(),
            ..ToolContext::new(cwd)
        }
    }
}
