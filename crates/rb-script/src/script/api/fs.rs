//! `rb.fs` (`lua-api.md` 2.1): files, for plugins that declared `fs`.
//!
//! Every path is made absolute against the session's working directory,
//! resolved through `..` and symlinks, and checked against the plugin's
//! `fs.read` or `fs.write` scopes. A symlink inside a scope that points
//! outside it is refused. The calls run on the VM's actor thread, so none is
//! meant for a large tree: `read` and `glob` have their own limits.

use super::access::{FsMode, absolute, check_fs, realpath, realpath_of_entry};
use super::authority::Caller;
use super::context::{ContextCell, HostContext};
use super::fail;
use mlua::{Lua, Table, Value};
use rb_lua::doc::{FnDoc, bind};
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

const DEFAULT_MAX_BYTES: u64 = 4 * 1024 * 1024;
const DEFAULT_GLOB_MAX: usize = 1000;
/// What one call that walks or hashes may spend. The calls run on the VM's
/// thread, which the watchdog gives up on when a callback does not come back
/// from native code (plugins 8.3), so a huge tree or file ends in an error
/// before that.
const WALK_ENTRIES: usize = 200_000;
const WORK_TIME: std::time::Duration = std::time::Duration::from_millis(1500);

/// How a path is looked at before the scope check.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Follow {
    /// The path, with every link on it followed.
    All,
    /// The directory the path is in, resolved. The last name stays a name:
    /// `stat`, `remove` and `rename` act on a link itself.
    Parent,
}

struct Target<'a> {
    lua: &'a Lua,
    caller: Caller,
    context: HostContext,
}

impl<'a> Target<'a> {
    fn new(lua: &'a Lua, context: &ContextCell) -> Self {
        Self {
            lua,
            caller: Caller::now(lua),
            context: context.for_call(lua),
        }
    }

    fn path(&self, what: &str, mode: FsMode, path: &str, follow: Follow) -> mlua::Result<PathBuf> {
        if path.is_empty() {
            return Err(fail(what, "the path is empty"));
        }
        let absolute = absolute(path, self.context.cwd.as_deref());
        let resolved = match follow {
            Follow::All => realpath(&absolute),
            Follow::Parent => realpath_of_entry(&absolute),
        };
        check_fs(self.lua, &self.caller, &self.context, what, mode, &resolved)?;
        // A record lock the daemon holds lives in this file, and the
        // process lets it go when anything here opens the file.
        if rb_tools::locked_paths::is_held(&resolved) {
            return Err(fail(
                what,
                "the path is a lock file this process holds, and opening it would let the lock go",
            ));
        }
        Ok(resolved)
    }
}

fn io(what: &str, path: &Path, error: std::io::Error) -> mlua::Error {
    fail(what, format!("{}: {error}", path.display()))
}

fn flag(what: &str, key: &str, value: &Value) -> mlua::Result<bool> {
    match value {
        Value::Boolean(flag) => Ok(*flag),
        _ => Err(fail(what, format!("option {key} must be a boolean"))),
    }
}

fn count(what: &str, key: &str, value: &Value) -> mlua::Result<u64> {
    match value {
        Value::Integer(n) if *n >= 0 => Ok(*n as u64),
        _ => Err(fail(
            what,
            format!("option {key} must be a non-negative integer"),
        )),
    }
}

fn kind_word(file_type: std::fs::FileType) -> &'static str {
    if file_type.is_symlink() {
        "symlink"
    } else if file_type.is_dir() {
        "dir"
    } else if file_type.is_file() {
        "file"
    } else {
        "other"
    }
}

fn seconds(time: std::io::Result<std::time::SystemTime>) -> (f64, i64) {
    match time.map(|t| t.duration_since(UNIX_EPOCH)) {
        Ok(Ok(after)) => (
            after.as_secs_f64(),
            i64::try_from(after.as_nanos()).unwrap_or(i64::MAX),
        ),
        _ => (0.0, 0),
    }
}

/// Write `data` to `path` through a temporary file in the same directory, so
/// a reader sees the old file or the new one and never half of it.
fn write_atomic(path: &Path, data: &[u8]) -> std::io::Result<()> {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let name = path.file_name().map_or_else(
        || "file".to_string(),
        |name| name.to_string_lossy().into_owned(),
    );
    let temp = dir.join(format!(
        ".{name}.{}.{}.tmp",
        std::process::id(),
        COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let result = (|| {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        if let Ok(meta) = std::fs::metadata(path) {
            let _ = file.set_permissions(meta.permissions());
        }
        file.write_all(data)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&temp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result
}

fn read_limited(path: &Path, max: u64) -> std::io::Result<Result<Vec<u8>, u64>> {
    let file = std::fs::File::open(path)?;
    let size = file.metadata()?.len();
    if size > max {
        return Ok(Err(size));
    }
    // The file may have grown since: read one byte past the limit to see.
    let mut bytes = Vec::with_capacity(size as usize);
    file.take(max + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max {
        return Ok(Err(bytes.len() as u64));
    }
    Ok(Ok(bytes))
}

struct GlobOptions {
    cwd: Option<String>,
    max: usize,
    hidden: bool,
    gitignore: bool,
}

fn glob_options(opts: Option<Table>) -> mlua::Result<GlobOptions> {
    let what = "rb.fs.glob";
    let mut found = GlobOptions {
        cwd: None,
        max: DEFAULT_GLOB_MAX,
        hidden: false,
        gitignore: true,
    };
    for (key, value) in super::options(what, opts, &["cwd", "max", "hidden", "gitignore"])? {
        match key.as_str() {
            "cwd" => match &value {
                Value::String(text) => found.cwd = Some(text.to_str()?.to_string()),
                _ => return Err(fail(what, "option cwd must be a string")),
            },
            "max" => found.max = count(what, &key, &value)? as usize,
            "hidden" => found.hidden = flag(what, &key, &value)?,
            _ => found.gitignore = flag(what, &key, &value)?,
        }
    }
    Ok(found)
}

/// The files under `root` whose path from `root` matches `pattern`, sorted.
/// A pattern with no `/` matches a file name at any depth, as in a
/// `.gitignore`.
fn glob(root: &Path, pattern: &str, options: &GlobOptions) -> Result<Vec<String>, String> {
    glob_within(root, pattern, options, WALK_ENTRIES, WORK_TIME)
}

fn glob_within(
    root: &Path,
    pattern: &str,
    options: &GlobOptions,
    entries: usize,
    time: std::time::Duration,
) -> Result<Vec<String>, String> {
    let started = std::time::Instant::now();
    let mut visited = 0usize;
    let anywhere = !pattern.contains('/');
    let matcher = globset::GlobBuilder::new(pattern)
        .literal_separator(true)
        .build()
        .map_err(|e| e.to_string())?
        .compile_matcher();
    let mut walk = ignore::WalkBuilder::new(root);
    walk.hidden(!options.hidden)
        .git_ignore(options.gitignore)
        .git_exclude(options.gitignore)
        .git_global(false)
        .ignore(options.gitignore)
        .parents(options.gitignore)
        .require_git(false)
        .follow_links(false)
        .sort_by_file_name(|a, b| a.cmp(b));
    let mut found = Vec::new();
    for entry in walk.build() {
        if found.len() >= options.max {
            break;
        }
        let Ok(entry) = entry else { continue };
        if entry.depth() == 0 {
            continue;
        }
        visited += 1;
        if visited > entries || (visited.is_multiple_of(256) && started.elapsed() > time) {
            return Err(format!(
                "the search passed its limit ({entries} entries or {} ms): narrow the pattern \
                 or the directory",
                time.as_millis()
            ));
        }
        let Ok(relative) = entry.path().strip_prefix(root) else {
            continue;
        };
        let hit = if anywhere {
            entry
                .path()
                .file_name()
                .is_some_and(|name| matcher.is_match(Path::new(name)))
        } else {
            matcher.is_match(relative)
        };
        if hit && !entry.file_type().is_some_and(|t| t.is_dir()) {
            found.push(relative.to_string_lossy().into_owned());
        }
    }
    found.sort();
    Ok(found)
}

fn copy_stat(lua: &Lua, meta: &std::fs::Metadata) -> mlua::Result<Table> {
    use std::os::unix::fs::PermissionsExt;
    let row = lua.create_table()?;
    row.set("kind", kind_word(meta.file_type()))?;
    row.set("size", meta.len())?;
    let (mtime, mtime_ns) = seconds(meta.modified());
    row.set("mtime", mtime)?;
    row.set("mtime_ns", mtime_ns)?;
    row.set("mode", meta.permissions().mode() & 0o7777)?;
    Ok(row)
}

pub fn install(lua: &Lua, context: ContextCell) -> mlua::Result<()> {
    let ns = super::child_table(&rb_lua::rb_table(lua)?, lua, "fs")?;
    let doc = |path: &str, signature: &str, text: &str| {
        FnDoc::sig(path, signature, text).capability("fs")
    };

    let ctx = context.clone();
    bind(
        lua,
        &ns,
        doc(
            "rb.fs.read",
            "fun(path: string, opts: { max_bytes: integer? }?): string",
            "Read a whole file. Raises when it is larger than `max_bytes` (4 MiB). Needs `fs.read`.",
        ),
        move |lua, (path, opts): (String, Option<Table>)| {
            let what = "rb.fs.read";
            let mut max = DEFAULT_MAX_BYTES;
            for (key, value) in super::options(what, opts, &["max_bytes"])? {
                max = count(what, &key, &value)?;
            }
            let target = Target::new(lua, &ctx).path(what, FsMode::Read, &path, Follow::All)?;
            match read_limited(&target, max).map_err(|e| io(what, &target, e))? {
                Ok(bytes) => lua.create_string(bytes),
                Err(size) => Err(fail(
                    what,
                    format!("{}: {size} bytes, over max_bytes ({max})", target.display()),
                )),
            }
        },
    )?;

    let ctx = context.clone();
    bind(
        lua,
        &ns,
        doc(
            "rb.fs.write",
            "fun(path: string, data: string, opts: { mkdir: boolean?, atomic: boolean? }?)",
            "Write a file, replacing it. `atomic` (default) writes a temporary file, syncs it and renames it over the target. `mkdir` makes the missing directories. Needs `fs.write`.",
        ),
        move |lua, (path, data, opts): (String, mlua::LuaString, Option<Table>)| {
            let what = "rb.fs.write";
            rb_lua::actor::refuse_at_load(lua, what)?;
            let _lease = super::admit_effect(lua, what)?;
            let (mut mkdir, mut atomic) = (false, true);
            for (key, value) in super::options(what, opts, &["mkdir", "atomic"])? {
                let value = flag(what, &key, &value)?;
                if key == "mkdir" {
                    mkdir = value;
                } else {
                    atomic = value;
                }
            }
            let target = Target::new(lua, &ctx).path(what, FsMode::Write, &path, Follow::All)?;
            if mkdir && let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent).map_err(|e| io(what, parent, e))?;
            }
            let bytes = data.as_bytes();
            if atomic {
                write_atomic(&target, &bytes)
            } else {
                std::fs::write(&target, &*bytes)
            }
            .map_err(|e| io(what, &target, e))
        },
    )?;

    let ctx = context.clone();
    bind(
        lua,
        &ns,
        doc(
            "rb.fs.append",
            "fun(path: string, data: string)",
            "Append to a file, making it when it is missing. Needs `fs.write`.",
        ),
        move |lua, (path, data): (String, mlua::LuaString)| {
            let what = "rb.fs.append";
            rb_lua::actor::refuse_at_load(lua, what)?;
            let _lease = super::admit_effect(lua, what)?;
            let target = Target::new(lua, &ctx).path(what, FsMode::Write, &path, Follow::All)?;
            let mut file = std::fs::OpenOptions::new()
                .append(true)
                .create(true)
                .open(&target)
                .map_err(|e| io(what, &target, e))?;
            file.write_all(&data.as_bytes())
                .map_err(|e| io(what, &target, e))
        },
    )?;

    let ctx = context.clone();
    bind(
        lua,
        &ns,
        doc(
            "rb.fs.exists",
            "fun(path: string): boolean",
            "Whether something is at the path, links followed. Needs `fs.read`.",
        ),
        move |lua, path: String| {
            let target =
                Target::new(lua, &ctx).path("rb.fs.exists", FsMode::Read, &path, Follow::All)?;
            Ok(target.exists())
        },
    )?;

    let ctx = context.clone();
    bind(
        lua,
        &ns,
        doc(
            "rb.fs.realpath",
            "fun(path: string): string?",
            "The path with every link followed, absolute, or `nil` when nothing is there. A link whose target is outside the directories the plugin may read is refused. Needs `fs.read`.",
        ),
        move |lua, path: String| {
            let target =
                Target::new(lua, &ctx).path("rb.fs.realpath", FsMode::Read, &path, Follow::All)?;
            Ok(target
                .exists()
                .then(|| target.to_string_lossy().into_owned()))
        },
    )?;

    let ctx = context.clone();
    bind(
        lua,
        &ns,
        doc(
            "rb.fs.stat",
            "fun(path: string): { kind: string, size: integer, mtime: number, mtime_ns: integer, mode: integer }?",
            "What is at the path, or `nil`. A link is described, not followed: `kind` is `file`, `dir`, `symlink` or `other`. `mtime` is unix seconds with a fraction, `mtime_ns` is exact, `mode` holds the permission bits. Needs `fs.read`.",
        ),
        move |lua, path: String| {
            let what = "rb.fs.stat";
            let target = Target::new(lua, &ctx).path(what, FsMode::Read, &path, Follow::Parent)?;
            match std::fs::symlink_metadata(&target) {
                Ok(meta) => Ok(Some(copy_stat(lua, &meta)?)),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(e) => Err(io(what, &target, e)),
            }
        },
    )?;

    let ctx = context.clone();
    bind(
        lua,
        &ns,
        doc(
            "rb.fs.list",
            "fun(dir: string): { name: string, kind: string }[]",
            "The entries of a directory, sorted by name. A link is listed as `symlink`. Needs `fs.read`.",
        ),
        move |lua, dir: String| {
            let what = "rb.fs.list";
            let target = Target::new(lua, &ctx).path(what, FsMode::Read, &dir, Follow::All)?;
            let mut rows: Vec<(String, &'static str)> = Vec::new();
            for entry in std::fs::read_dir(&target).map_err(|e| io(what, &target, e))? {
                let entry = entry.map_err(|e| io(what, &target, e))?;
                let kind = entry
                    .file_type()
                    .map(kind_word)
                    .map_err(|e| io(what, &entry.path(), e))?;
                rows.push((entry.file_name().to_string_lossy().into_owned(), kind));
            }
            rows.sort();
            let out = lua.create_table()?;
            for (index, (name, kind)) in rows.into_iter().enumerate() {
                let row = lua.create_table()?;
                row.set("name", name)?;
                row.set("kind", kind)?;
                out.set(index + 1, row)?;
            }
            Ok(out)
        },
    )?;

    let ctx = context.clone();
    bind(
        lua,
        &ns,
        doc(
            "rb.fs.glob",
            "fun(pattern: string, opts: { cwd: string?, max: integer?, hidden: boolean?, gitignore: boolean? }?): string[]",
            "The files whose path from `cwd` (the session's directory) matches the glob, as paths from `cwd`, sorted. A pattern with no `/` matches names at any depth. At most `max` (1000). Hidden files are left out unless `hidden`, and `.gitignore` is honored unless `gitignore = false`. Links are not followed. Needs `fs.read`.",
        ),
        move |lua, (pattern, opts): (String, Option<Table>)| {
            let what = "rb.fs.glob";
            let options = glob_options(opts)?;
            let access = Target::new(lua, &ctx);
            let root = match &options.cwd {
                Some(cwd) => cwd.clone(),
                None => access
                    .context
                    .cwd
                    .as_ref()
                    .map(|cwd| cwd.to_string_lossy().into_owned())
                    .ok_or_else(|| fail(what, "no directory to search: pass opts.cwd"))?,
            };
            let root = access.path(what, FsMode::Read, &root, Follow::All)?;
            glob(&root, &pattern, &options).map_err(|e| fail(what, e))
        },
    )?;

    let ctx = context.clone();
    bind(
        lua,
        &ns,
        doc(
            "rb.fs.mkdir",
            "fun(path: string, opts: { parents: boolean? }?)",
            "Make a directory, and its missing parents unless `parents = false`. Needs `fs.write`.",
        ),
        move |lua, (path, opts): (String, Option<Table>)| {
            let what = "rb.fs.mkdir";
            rb_lua::actor::refuse_at_load(lua, what)?;
            let _lease = super::admit_effect(lua, what)?;
            let mut parents = true;
            for (key, value) in super::options(what, opts, &["parents"])? {
                parents = flag(what, &key, &value)?;
            }
            let target = Target::new(lua, &ctx).path(what, FsMode::Write, &path, Follow::All)?;
            if parents {
                std::fs::create_dir_all(&target)
            } else {
                std::fs::create_dir(&target)
            }
            .map_err(|e| io(what, &target, e))
        },
    )?;

    let ctx = context.clone();
    bind(
        lua,
        &ns,
        doc(
            "rb.fs.remove",
            "fun(path: string, opts: { recursive: boolean? }?)",
            "Remove a file, a link (not what it points at) or an empty directory. `recursive` removes a directory with what is in it. Raises when nothing is there. Needs `fs.write`.",
        ),
        move |lua, (path, opts): (String, Option<Table>)| {
            let what = "rb.fs.remove";
            rb_lua::actor::refuse_at_load(lua, what)?;
            let _lease = super::admit_effect(lua, what)?;
            let mut recursive = false;
            for (key, value) in super::options(what, opts, &["recursive"])? {
                recursive = flag(what, &key, &value)?;
            }
            let target = Target::new(lua, &ctx).path(what, FsMode::Write, &path, Follow::Parent)?;
            let meta = std::fs::symlink_metadata(&target).map_err(|e| io(what, &target, e))?;
            if meta.file_type().is_dir() {
                if recursive {
                    std::fs::remove_dir_all(&target)
                } else {
                    std::fs::remove_dir(&target)
                }
            } else {
                std::fs::remove_file(&target)
            }
            .map_err(|e| io(what, &target, e))
        },
    )?;

    let ctx = context.clone();
    bind(
        lua,
        &ns,
        doc(
            "rb.fs.rename",
            "fun(from: string, to: string)",
            "Move a file or directory. Both paths need `fs.write` scope.",
        ),
        move |lua, (from, to): (String, String)| {
            let what = "rb.fs.rename";
            rb_lua::actor::refuse_at_load(lua, what)?;
            let _lease = super::admit_effect(lua, what)?;
            let access = Target::new(lua, &ctx);
            let from = access.path(what, FsMode::Write, &from, Follow::Parent)?;
            let to = access.path(what, FsMode::Write, &to, Follow::Parent)?;
            std::fs::rename(&from, &to)
                .map_err(|e| fail(what, format!("{} to {}: {e}", from.display(), to.display())))
        },
    )?;

    let ctx = context;
    bind(
        lua,
        &ns,
        doc(
            "rb.fs.sha256",
            "fun(path: string): string",
            "The SHA-256 of a file's content, in lowercase hex. Needs `fs.read`.",
        ),
        move |lua, path: String| {
            let what = "rb.fs.sha256";
            let target = Target::new(lua, &ctx).path(what, FsMode::Read, &path, Follow::All)?;
            let mut file = std::fs::File::open(&target).map_err(|e| io(what, &target, e))?;
            let mut hasher = Sha256::new();
            let mut chunk = [0u8; 64 * 1024];
            let started = std::time::Instant::now();
            loop {
                let n = file.read(&mut chunk).map_err(|e| io(what, &target, e))?;
                if n == 0 {
                    break;
                }
                hasher.update(&chunk[..n]);
                if started.elapsed() > WORK_TIME {
                    return Err(fail(
                        what,
                        format!(
                            "{} is too large to hash within {} ms",
                            target.display(),
                            WORK_TIME.as_millis()
                        ),
                    ));
                }
            }
            Ok(hasher
                .finalize()
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>())
        },
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rb_testing::TestDir;

    #[test]
    fn a_glob_over_too_many_entries_is_an_error_and_not_a_hang() {
        let dir = TestDir::new();
        for n in 0..20 {
            std::fs::write(dir.path().join(format!("f{n}.txt")), "x").unwrap();
        }
        let options = GlobOptions {
            cwd: None,
            max: usize::MAX,
            hidden: false,
            gitignore: false,
        };
        let found = glob_within(dir.path(), "*.rs", &options, 100, WORK_TIME);
        assert_eq!(found, Ok(Vec::new()));
        let error = glob_within(dir.path(), "*.rs", &options, 5, WORK_TIME).unwrap_err();
        assert!(
            error.contains("the search passed its limit (5 entries"),
            "{error}"
        );
    }
}
