//! The JSON files in the data dir that more than one flow, or more than one
//! process, changes: `secrets.json` and `state.json`.
//!
//! A file is one JSON object. Each flow owns a section of it, named by a path
//! of keys (`["providers", "zai"]`, `["projects", "/w/app", "mcp_servers"]`),
//! and reads or changes only that section. Everything else in the file
//! passes through untouched, so the flows do not need to know each other's
//! types, and a section this build does not know survives a write.
//!
//! The file is read again on every call, so a change another process made
//! counts at once. A change takes an `flock` on a lock file beside the data
//! file, reads under it, applies the edit and replaces the file by a rename
//! of a temporary file no other writer shares, so no change is lost and a
//! reader never sees half a write. Both files hold secrets or private
//! decisions, so every file this module creates is mode 0600.

/// Read every record of a section one by one. A record that does not have
/// the shape of `T` is skipped with one log line, so one bad record costs
/// only itself; a write of the section as `Value`s keeps it as it was.
pub fn decode_records<T: serde::de::DeserializeOwned>(
    records: std::collections::BTreeMap<String, Value>,
    what: &str,
) -> std::collections::BTreeMap<String, T> {
    records
        .into_iter()
        .filter_map(|(key, value)| match serde_json::from_value(value) {
            Ok(record) => Some((key, record)),
            Err(error) => {
                tracing::warn!(
                    target: "rustbucket::store",
                    section = what,
                    record = key,
                    %error,
                    "skipping a record that does not read"
                );
                None
            }
        })
        .collect()
}

/// Where things live in the data dir and what the sections of its two files
/// are called. The one place a name is spelled.
pub mod layout {
    /// Every secret: provider logins and keys, MCP logins. Mode 0600. Not
    /// `credentials.json`, which older builds read as a store of keys only
    /// and rewrite whole.
    pub const SECRETS_FILE: &str = "secrets.json";
    /// Program state that is not secret: registrations, the last selection,
    /// trust, grant answers, the answers of cards per project.
    pub const STATE_FILE: &str = "state.json";
    /// Held while a browser sign-in waits, so a second flow joins the first.
    /// Not `auth.lock.json`: an older build deletes that file when it finds
    /// the pid in it dead, and waits on it when the pid is alive.
    pub const LOGIN_LOCK_FILE: &str = "secrets.login.lock";
    /// Held by whoever copies the old data files, so a second copier waits
    /// and then finds everything recorded.
    pub const MIGRATE_LOCK_FILE: &str = "state.json.migrate.lock";

    /// `secrets.json`: `{ name: { type: oauth | api_key, .. } }`.
    pub const CRED_PROVIDERS: &str = "providers";
    /// `secrets.json`: MCP OAuth logins, by server URL.
    pub const CRED_MCP: &str = "mcp";
    /// `secrets.json`: `{ VAR: key }`, the value an entry whose auth reads
    /// `VAR` uses when the process does not set it.
    pub const CRED_ENV: &str = "env";

    /// `state.json`: when each old data file was copied in, by file name.
    pub const MIGRATED: &str = "migrated";
    /// `state.json`: `{ name: { auth } }`, the providers added in the app.
    pub const PROVIDERS: &str = "providers";
    /// `state.json`: the provider and model last chosen, as an older build
    /// kept them. They live in the config dir's `settings.json` now, and the
    /// first start moves them there.
    pub const SELECTION: &str = "selection";
    /// `state.json`: the values of the config dir's `settings.json` that
    /// hide one of `init.lua`, by `rb.opt` path, as the user was last told
    /// of them.
    pub const SETTINGS_HIDDEN_SHOWN: &str = "settings_hidden_shown";
    /// `state.json`: trusted workspaces, by directory.
    pub const TRUST: &str = "trust";
    /// `state.json`: the hash of the project files each project a
    /// `rb.trust` line trusts had at the last session, by project root. Not
    /// a trust record: it only tells when the files changed.
    pub const CONFIG_TRUST: &str = "config_trust";
    /// `state.json`: plugin grant answers, by plugin root.
    pub const GRANTS: &str = "grants";
    /// `state.json`: one entry per project root, holding the answers given
    /// to cards in that project.
    pub const PROJECTS: &str = "projects";
    /// In a project: the rules "allow for this project" recorded.
    pub const PROJECT_PERMISSION_RULES: &str = "permission_rules";
    /// In a project: the MCP servers approved, by name.
    pub const PROJECT_MCP_SERVERS: &str = "mcp_servers";
    /// In a project: grant answers given for this project only.
    pub const PROJECT_GRANTS: &str = "grants";
    /// Prefix of the project key that holds rules moved from an approvals
    /// file whose directory could not be told.
    pub const UNKNOWN_PROJECT_PREFIX: &str = "unknown:";
}

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

/// Writers in this process take turns here before they queue on the `flock`,
/// which orders the writers of other processes and other handles.
static WRITE_LOCK: Mutex<()> = Mutex::new(());

/// Names the temporary files of this process apart.
static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// An exclusive `flock` on `path`, held until it drops.
pub struct FileLock(std::fs::File);

impl FileLock {
    pub fn take(path: &Path) -> std::io::Result<Self> {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::OpenOptionsExt;
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(path)?;
        loop {
            // SAFETY: the descriptor is open for as long as `file` is.
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } == 0 {
                return Ok(Self(file));
            }
            let error = std::io::Error::last_os_error();
            if error.kind() != std::io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        use std::os::fd::AsRawFd;
        // SAFETY: as in `take`. Closing the file would release it anyway.
        unsafe { libc::flock(self.0.as_raw_fd(), libc::LOCK_UN) };
    }
}

/// What reading the whole file gave.
enum Loaded {
    Map(Map<String, Value>),
    /// It exists and is not a JSON object.
    Unparsed,
    /// It could not be read.
    Io(std::io::Error),
}

/// One such file. Cheap to build: it holds a path.
#[derive(Clone, Debug)]
pub struct JsonFile {
    path: PathBuf,
    /// What the file holds, for the log: `state`, `credentials`.
    what: &'static str,
}

impl JsonFile {
    pub fn at(path: impl Into<PathBuf>, what: &'static str) -> Self {
        Self {
            path: path.into(),
            what,
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The whole object as the file holds it now, or why it cannot be had.
    fn read_all(&self) -> Loaded {
        let text = match std::fs::read_to_string(&self.path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Loaded::Map(Map::new());
            }
            // Invalid UTF-8 is a file that is not JSON. Anything else
            // (permissions, a full descriptor table, a disk error) says
            // nothing about what the file holds.
            Err(error) if error.kind() == std::io::ErrorKind::InvalidData => {
                tracing::warn!(target: "rustbucket::store", file = self.what, %error, "the file is not text");
                return Loaded::Unparsed;
            }
            Err(error) => return Loaded::Io(error),
        };
        match serde_json::from_str::<Value>(&text) {
            Ok(Value::Object(map)) => Loaded::Map(map),
            Ok(_) => {
                tracing::warn!(target: "rustbucket::store", file = self.what, "the file is not an object");
                Loaded::Unparsed
            }
            Err(error) => {
                tracing::warn!(
                    target: "rustbucket::store",
                    file = self.what,
                    %error,
                    "the file does not parse, so it holds nothing"
                );
                Loaded::Unparsed
            }
        }
    }

    /// What a reader sees: the object, or `None` for a file that cannot be
    /// read or does not parse.
    fn load(&self) -> Option<Map<String, Value>> {
        match self.read_all() {
            Loaded::Map(map) => Some(map),
            Loaded::Unparsed => None,
            Loaded::Io(error) => {
                tracing::warn!(
                    target: "rustbucket::store",
                    file = self.what,
                    %error,
                    "the file cannot be read, so it holds nothing"
                );
                None
            }
        }
    }

    /// Whether a write would keep what the file holds: it is missing, or it
    /// parses as an object. A file that fails this is copied to `.bad` by the
    /// next write; a flow that must not do that checks first.
    pub fn is_sound(&self) -> bool {
        matches!(self.read_all(), Loaded::Map(_))
    }

    /// The section at `at`, `T::default()` when it is absent or has another
    /// shape.
    pub fn read_at<T: DeserializeOwned + Default>(&self, at: &[&str]) -> T {
        self.load()
            .and_then(|map| section(&map, at).cloned())
            .and_then(|value| from_section(value, self.what, at))
            .unwrap_or_default()
    }

    /// Read the section at `at`, apply `edit` and write it back, with no
    /// other writer in between. A section that serializes to `null` (a
    /// `None`) is removed.
    pub fn change_at<T: Serialize + DeserializeOwned + Default, R>(
        &self,
        at: &[&str],
        edit: impl FnOnce(&mut T) -> R,
    ) -> std::io::Result<R> {
        self.change(at, edit, false)
    }

    /// [`JsonFile::change_at`] that refuses, and writes nothing, when the
    /// file holds something that does not parse as an object: a file a
    /// person edits by hand keeps their typo for them to fix instead of
    /// losing every other value to the write. The error names the file.
    pub fn change_sound_at<T: Serialize + DeserializeOwned + Default, R>(
        &self,
        at: &[&str],
        edit: impl FnOnce(&mut T) -> R,
    ) -> std::io::Result<R> {
        self.change(at, edit, true)
    }

    fn change<T: Serialize + DeserializeOwned + Default, R>(
        &self,
        at: &[&str],
        edit: impl FnOnce(&mut T) -> R,
        keep_unsound: bool,
    ) -> std::io::Result<R> {
        let _turn = WRITE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        // The read happens under the lock, so a change another process made
        // a moment ago is in `map`.
        let _lock = FileLock::take(&self.lock_path())?;
        let mut map = match self.read_all() {
            Loaded::Map(map) => map,
            Loaded::Unparsed if keep_unsound => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!(
                        "{} is not a JSON object: fix it or remove it",
                        self.path.display()
                    ),
                ));
            }
            // The file holds something else than this program writes, and the
            // write replaces it: keep the bytes.
            Loaded::Unparsed => {
                self.keep_unreadable_copy();
                Map::new()
            }
            // Writing a map of one section over a file that could not be
            // read could drop every other section.
            Loaded::Io(error) => return Err(error),
        };
        let mut value: T = section(&map, at)
            .cloned()
            .and_then(|value| from_section(value, self.what, at))
            .unwrap_or_default();
        let result = edit(&mut value);
        let value = serde_json::to_value(&value).map_err(std::io::Error::other)?;
        put(&mut map, at, value);
        self.write(&map)?;
        Ok(result)
    }

    fn lock_path(&self) -> PathBuf {
        let mut name = self.path.file_name().unwrap_or_default().to_os_string();
        name.push(".lock");
        self.path.with_file_name(name)
    }

    /// A file that does not parse is about to be replaced. It may hold the
    /// only copy of a secret, so keep the bytes.
    fn keep_unreadable_copy(&self) {
        let mut name = self.path.file_name().unwrap_or_default().to_os_string();
        name.push(".bad");
        let copy = self.path.with_file_name(name);
        if let Ok(bytes) = std::fs::read(&self.path) {
            let _ = write_private(&copy, &bytes, true);
            tracing::warn!(
                target: "rustbucket::store",
                file = self.what,
                copy = %copy.display(),
                "kept a copy of the file that did not parse"
            );
        }
    }

    fn write(&self, map: &Map<String, Value>) -> std::io::Result<()> {
        let text = serde_json::to_string_pretty(map).map_err(std::io::Error::other)?;
        let mut name = self.path.file_name().unwrap_or_default().to_os_string();
        name.push(format!(
            ".{}.{}.tmp",
            std::process::id(),
            TMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let tmp = self.path.with_file_name(name);
        let written = write_private(&tmp, text.as_bytes(), false)
            .and_then(|()| std::fs::rename(&tmp, &self.path))
            .and_then(|()| sync_dir(self.path.parent()));
        if written.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        written
    }
}

fn section<'a>(map: &'a Map<String, Value>, at: &[&str]) -> Option<&'a Value> {
    let (first, rest) = at.split_first()?;
    let mut value = map.get(*first)?;
    for key in rest {
        value = value.as_object()?.get(*key)?;
    }
    Some(value)
}

fn from_section<T: DeserializeOwned>(value: Value, what: &str, at: &[&str]) -> Option<T> {
    match serde_json::from_value(value) {
        Ok(section) => Some(section),
        Err(error) => {
            tracing::warn!(
                target: "rustbucket::store",
                file = what,
                section = at.join("."),
                %error,
                "the section has an unexpected shape, so it holds nothing"
            );
            None
        }
    }
}

/// Set the value at `at`, creating the objects on the way. `null` removes it.
fn put(map: &mut Map<String, Value>, at: &[&str], value: Value) {
    let Some((first, rest)) = at.split_first() else {
        return;
    };
    if rest.is_empty() {
        if value.is_null() {
            map.remove(*first);
        } else {
            map.insert((*first).to_string(), value);
        }
        return;
    }
    let child = map
        .entry((*first).to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    if !child.is_object() {
        *child = Value::Object(Map::new());
    }
    if let Value::Object(child) = child {
        put(child, rest, value);
    }
}

/// Write `bytes` to `path` through a file that only the owner can read from
/// the moment it exists, flushed to disk before it is moved into place.
fn write_private(path: &Path, bytes: &[u8], replace: bool) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).mode(0o600);
    if replace {
        options.create(true).truncate(true);
    } else {
        options.create_new(true);
    }
    let mut file = options.open(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

/// Flush the directory entry of a rename, so the new file survives a crash.
fn sync_dir(dir: Option<&Path>) -> std::io::Result<()> {
    match dir {
        Some(dir) => std::fs::File::open(dir)?.sync_all(),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests;
