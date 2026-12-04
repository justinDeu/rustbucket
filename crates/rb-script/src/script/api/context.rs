//! What the bindings know about the host they run in: where the data, the
//! config and the home directory are, and which session the VM serves.
//!
//! The loader sets it before any script runs (`LuaHost::set_context`), so a
//! plugin that reads a file at load finds its `$data` and `$cwd` already.

use mlua::Lua;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

/// A directory of a session's workspace.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionDir {
    pub path: PathBuf,
    /// Whether the session's file tools may write here. A directory added
    /// for reading only is not one a plugin's `$cwd` may write.
    pub writable: bool,
}

/// The directories and the session of one VM. Every field is optional: a VM
/// built for a test, or for a tool that only reads providers, knows none.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HostContext {
    /// The daemon's data directory: `plugin-data/` lives under it.
    pub data_dir: Option<PathBuf>,
    /// The user's config directory, `$config` of a capability.
    pub config_dir: Option<PathBuf>,
    /// The user's home directory, `$home` of a capability and `~` of
    /// `rb.path.expand`.
    pub home: Option<PathBuf>,
    /// The working directory of the session the VM serves, `$cwd` of a
    /// capability and the directory relative paths and processes start in.
    pub cwd: Option<PathBuf>,
    /// The directory the project's own files are in, which names the
    /// `project:<hash>` namespace of `rb.store`. Unset for a session that
    /// may not load project code: the project then has no store.
    pub project_dir: Option<PathBuf>,
    /// The top-level session of the VM. Timers a script creates at load
    /// belong to it.
    pub session_id: Option<String>,
    /// The directories of the session the call runs for: its working
    /// directory, then the directories added to its workspace. Filled in by
    /// [`ContextCell::for_call`]; empty when the host was not told of the
    /// session.
    pub dirs: Vec<SessionDir>,
}

impl HostContext {
    /// The context of a session opened by an engine with these directories.
    pub fn for_session(
        data_dir: PathBuf,
        config_dir: PathBuf,
        cwd: Option<PathBuf>,
        session_id: Option<String>,
    ) -> Self {
        Self {
            data_dir: Some(data_dir),
            config_dir: Some(config_dir),
            home: std::env::var_os("HOME").map(PathBuf::from),
            cwd,
            project_dir: None,
            session_id,
            dirs: Vec::new(),
        }
    }

    /// `<data>/plugin-data/<namespace>`, where a plugin's own files and its
    /// store live.
    pub fn plugin_data(&self, namespace: &str) -> Option<PathBuf> {
        Some(self.data_dir.as_ref()?.join("plugin-data").join(namespace))
    }
}

/// The context the bindings of one VM share. Cheap to clone.
#[derive(Clone, Default)]
pub struct ContextCell {
    context: Arc<Mutex<HostContext>>,
    /// The directories of each session the VM serves, by session id: a child
    /// agent has its own working directory and roots.
    dirs: Arc<Mutex<HashMap<String, Vec<SessionDir>>>>,
}

fn locked<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

impl ContextCell {
    pub fn get(&self) -> HostContext {
        locked(&self.context).clone()
    }

    pub fn set(&self, context: HostContext) {
        *locked(&self.context) = context;
    }

    /// The context for a call made by the running callback: the VM's, with
    /// the directories of the callback's session. A call at load, which has
    /// no callback, gets those of the VM's top-level session.
    pub fn for_call(&self, lua: &Lua) -> HostContext {
        let mut context = self.get();
        let session = rb_lua::actor::current_session(lua).or_else(|| context.session_id.clone());
        if let Some(dirs) = session.and_then(|session| locked(&self.dirs).get(&session).cloned()) {
            context.dirs = dirs;
        }
        context
    }

    /// Record the working directory and the added roots of `session`.
    pub fn set_session_dirs(&self, session: &str, dirs: Vec<SessionDir>) {
        locked(&self.dirs).insert(session.to_string(), dirs);
    }

    /// What was recorded for `session`. This is the lock-free-of-session-record
    /// authority used while a turn holds the record mutex.
    pub fn session_dirs(&self, session: &str) -> Vec<SessionDir> {
        locked(&self.dirs).get(session).cloned().unwrap_or_default()
    }

    /// Forget a session that closed.
    pub fn forget_session(&self, session: &str) {
        locked(&self.dirs).remove(session);
    }

    /// Take over what `other` knows of its sessions, when a fresh VM takes
    /// the place of one that the sessions outlive.
    pub fn adopt_sessions(&self, other: &ContextCell) {
        let theirs = locked(&other.dirs).clone();
        locked(&self.dirs).extend(theirs);
    }
}
