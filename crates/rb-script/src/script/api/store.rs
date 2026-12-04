//! `rb.store` (`lua-api.md` 2.4): a small JSON store of each plugin's own,
//! machine-wide.
//!
//! The file is `<data>/plugin-data/<directory>/store.json`. The directory is
//! the plugin's name, `_user` for the user's files, and `_project-<hash>` for
//! a trusted project's (`project:<hash>` in a message), so one project's
//! values never reach another's and no plugin name can reach either. A write replaces the file through a
//! temporary file and a rename, and takes a lock on the namespace first, so
//! sessions of one daemon, and daemons of one machine, do not lose each
//! other's keys. A namespace holds at most 1 MiB.

use super::context::{ContextCell, HostContext};
use super::fail;
use mlua::{Lua, Value};
use rb_lua::attribution::{Owner, effective};
use rb_lua::doc::{FnDoc, bind};
use serde_json::{Map, Value as Json};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// The most one namespace's file may hold.
pub const MAX_STORE_BYTES: usize = 1024 * 1024;
const MAX_KEY_BYTES: usize = 256;

/// The namespace a call belongs to, and the directory under `plugin-data/`
/// that holds it. A plugin's directory is its name, which starts with a
/// letter, so the user's `_user` and a project's `_project-<hash>` cannot be
/// a plugin's. A project with no known directory has no store: hashing an
/// empty path would give every such project one shared namespace.
fn namespace(owner: &Owner, context: &HostContext, what: &str) -> mlua::Result<(String, String)> {
    Ok(match owner {
        Owner::Plugin(name) => (name.clone(), name.clone()),
        Owner::Project => {
            let Some(dir) = context.project_dir.as_deref() else {
                return Err(fail(
                    what,
                    "this session has no trusted project directory, so the project has no store",
                ));
            };
            let digest = Sha256::digest(dir.to_string_lossy().as_bytes());
            let hash: String = digest.iter().take(8).map(|b| format!("{b:02x}")).collect();
            (format!("project:{hash}"), format!("_project-{hash}"))
        }
        Owner::User | Owner::Host => ("user".to_string(), "_user".to_string()),
    })
}

/// The in-process locks, one per store file.
fn file_lock(path: &Path) -> Arc<Mutex<()>> {
    static LOCKS: Mutex<Option<HashMap<PathBuf, Arc<Mutex<()>>>>> = Mutex::new(None);
    let mut locks = LOCKS.lock().unwrap_or_else(|e| e.into_inner());
    locks
        .get_or_insert_with(HashMap::new)
        .entry(path.to_path_buf())
        .or_default()
        .clone()
}

/// Holds an exclusive `flock` on a file until it drops.
struct FileLock(std::fs::File);

impl FileLock {
    fn take(path: &Path) -> std::io::Result<Self> {
        use std::os::fd::AsRawFd;
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path)?;
        // SAFETY: the descriptor is open and owned by `file` for this call.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(Self(file))
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        use std::os::fd::AsRawFd;
        // SAFETY: as in `take`.
        unsafe { libc::flock(self.0.as_raw_fd(), libc::LOCK_UN) };
    }
}

struct Store {
    dir: PathBuf,
    namespace: String,
}

impl Store {
    fn of(context: &HostContext, owner: &Owner, what: &str) -> mlua::Result<Self> {
        let (namespace, dir) = namespace(owner, context, what)?;
        let dir = context
            .plugin_data(&dir)
            .ok_or_else(|| fail(what, "this host has no data directory"))?;
        Ok(Self { dir, namespace })
    }

    fn file(&self) -> PathBuf {
        self.dir.join("store.json")
    }

    fn read(&self, what: &str) -> mlua::Result<Map<String, Json>> {
        let text = match std::fs::read_to_string(self.file()) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Map::new()),
            Err(e) => return Err(fail(what, format!("{}: {e}", self.file().display()))),
        };
        match serde_json::from_str::<Json>(&text) {
            Ok(Json::Object(map)) => Ok(map),
            _ => Err(fail(
                what,
                format!(
                    "{} is not a JSON object. Fix or remove it: the store will not overwrite it",
                    self.file().display()
                ),
            )),
        }
    }

    /// Run `change` on the stored object and write the result, under the
    /// locks.
    fn update(
        &self,
        what: &str,
        change: impl FnOnce(&mut Map<String, Json>) -> mlua::Result<()>,
    ) -> mlua::Result<()> {
        let io = |e: std::io::Error| fail(what, format!("{}: {e}", self.dir.display()));
        std::fs::create_dir_all(&self.dir).map_err(io)?;
        let in_process = file_lock(&self.file());
        let _held = in_process.lock().unwrap_or_else(|e| e.into_inner());
        let _flock = FileLock::take(&self.dir.join("store.lock")).map_err(io)?;
        let mut map = self.read(what)?;
        change(&mut map)?;
        let text = serde_json::to_string(&Json::Object(map))
            .map_err(|e| fail(what, format!("cannot encode the store: {e}")))?;
        if text.len() > MAX_STORE_BYTES {
            return Err(fail(
                what,
                format!(
                    "the store of {} would pass its {} byte cap",
                    self.namespace, MAX_STORE_BYTES
                ),
            ));
        }
        let temp = self.dir.join(format!("store.{}.tmp", std::process::id()));
        let written = (|| {
            let mut file = std::fs::File::create(&temp)?;
            file.write_all(text.as_bytes())?;
            file.sync_all()?;
            drop(file);
            std::fs::rename(&temp, self.file())
        })();
        if written.is_err() {
            let _ = std::fs::remove_file(&temp);
        }
        written.map_err(io)
    }
}

fn key(what: &str, key: String) -> mlua::Result<String> {
    if key.is_empty() || key.len() > MAX_KEY_BYTES {
        return Err(fail(
            what,
            format!("a key is 1 to {MAX_KEY_BYTES} bytes, not {}", key.len()),
        ));
    }
    Ok(key)
}

pub fn install(lua: &Lua, context: ContextCell) -> mlua::Result<()> {
    let ns = super::child_table(&rb_lua::rb_table(lua)?, lua, "store")?;

    // `rb.plugin.data_dir()` (`lua-api.md` 1.5): where a plugin keeps files.
    // Writing there needs `fs.write` with `$data`.
    let ctx = context.clone();
    bind(
        lua,
        &super::child_table(&rb_lua::rb_table(lua)?, lua, "plugin")?,
        FnDoc::sig(
            "rb.plugin.data_dir",
            "fun(): string",
            "The calling plugin's own directory, `<data>/plugin-data/<name>/`, made on the first call. Your files get `_user`, a project's get `_project-<hash>`. Writing there needs `fs.write` with `$data`.",
        ),
        move |lua, ()| {
            let what = "rb.plugin.data_dir";
            let store = Store::of(&ctx.get(), &effective(lua).owner, what)?;
            std::fs::create_dir_all(&store.dir)
                .map_err(|e| fail(what, format!("{}: {e}", store.dir.display())))?;
            Ok(store.dir.to_string_lossy().into_owned())
        },
    )?;

    let ctx = context.clone();
    bind(
        lua,
        &ns,
        FnDoc::sig(
            "rb.store.get",
            "fun(key: string): json",
            "The value kept under `key`, or `nil`. The store is the calling plugin's own, machine-wide.",
        ),
        move |lua, name: String| {
            let what = "rb.store.get";
            let store = Store::of(&ctx.get(), &effective(lua).owner, what)?;
            match store.read(what)?.get(&key(what, name)?) {
                Some(value) => Ok(rb_lua::json::to_lua(lua, value)?),
                None => Ok(Value::Nil),
            }
        },
    )?;

    let ctx = context.clone();
    bind(
        lua,
        &ns,
        FnDoc::sig(
            "rb.store.set",
            "fun(key: string, value: json)",
            "Keep a value under `key`. `nil` removes the key and `rb.json.null` stores null. A namespace holds 1 MiB.",
        ),
        move |lua, (name, value): (String, Value)| {
            let what = "rb.store.set";
            rb_lua::actor::refuse_at_load(lua, what)?;
            let _lease = super::admit_effect(lua, what)?;
            let name = key(what, name)?;
            let value = match value {
                Value::Nil => None,
                other => Some(
                    rb_lua::json::from_lua(&other)
                        .map_err(|e| fail(what, format!("value: {e}")))?,
                ),
            };
            Store::of(&ctx.get(), &effective(lua).owner, what)?.update(what, |map| {
                match value {
                    Some(value) => {
                        map.insert(name, value);
                    }
                    None => {
                        map.remove(&name);
                    }
                }
                Ok(())
            })
        },
    )?;

    let ctx = context.clone();
    bind(
        lua,
        &ns,
        FnDoc::sig(
            "rb.store.delete",
            "fun(key: string)",
            "Remove a key. A key that is not there is no error.",
        ),
        move |lua, name: String| {
            let what = "rb.store.delete";
            rb_lua::actor::refuse_at_load(lua, what)?;
            let _lease = super::admit_effect(lua, what)?;
            let name = key(what, name)?;
            Store::of(&ctx.get(), &effective(lua).owner, what)?.update(what, |map| {
                map.remove(&name);
                Ok(())
            })
        },
    )?;

    bind(
        lua,
        &ns,
        FnDoc::sig(
            "rb.store.keys",
            "fun(prefix: string?): string[]",
            "The keys, sorted, that start with `prefix`.",
        ),
        move |lua, prefix: Option<String>| {
            let what = "rb.store.keys";
            let store = Store::of(&context.get(), &effective(lua).owner, what)?;
            let prefix = prefix.unwrap_or_default();
            // `Map` keeps its keys sorted.
            Ok(store
                .read(what)?
                .keys()
                .filter(|name| name.starts_with(&prefix))
                .cloned()
                .collect::<Vec<_>>())
        },
    )?;
    Ok(())
}
