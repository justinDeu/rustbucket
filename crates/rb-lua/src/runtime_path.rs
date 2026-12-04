//! The runtime path and `require` (plugins 2.5).
//!
//! One searcher walks the module roots in priority order, highest first, and
//! resolves `a.b.c` as `<root>/lua/a/b/c.lua`, then `<root>/lua/a/b/c/init.lua`.
//! `package.path` and `package.cpath` are empty in every VM this crate builds,
//! and the C searchers and `package.loadlib` are gone, so no `./?.lua` lookup
//! reaches the daemon's working directory (`maps/lua-daemon.md` defect 16) and
//! no C module loads.

use crate::shared::{Shared, lock};
use mlua::{Function, Lua, MultiValue, Table, Value};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

/// A source of modules.
#[derive(Clone, Debug)]
pub enum PluginRoot {
    /// A directory that holds `lua/`.
    Dir(PathBuf),
    /// The user's config directory, or a trusted project's `.rustbucket/`: it holds
    /// `lua/` and, for compatibility with the config directories that exist,
    /// modules at its top level.
    Config(PathBuf),
    /// Files embedded in the binary: path and source. `prefix` is what the
    /// table puts in front of a path under this root, such as `permissions/`
    /// in a table that holds every bundled plugin.
    Embedded {
        files: &'static [(&'static str, &'static str)],
        prefix: String,
    },
    /// Files read into memory, by path under the root. A loader that checked
    /// a tree against a hash runs these bytes and never reads the disk again.
    Owned(std::sync::Arc<std::collections::BTreeMap<String, String>>),
}

impl PluginRoot {
    /// Embedded files whose paths are relative to the root.
    pub fn embedded(files: &'static [(&'static str, &'static str)]) -> Self {
        Self::embedded_under(files, "")
    }

    /// Embedded files of one directory of a table: `prefix` is the
    /// directory, with its trailing slash.
    pub fn embedded_under(
        files: &'static [(&'static str, &'static str)],
        prefix: impl Into<String>,
    ) -> Self {
        Self::Embedded {
            files,
            prefix: prefix.into(),
        }
    }

    /// The text of the file at `rel`, when there is one and it is text.
    pub fn read(&self, rel: &str) -> Option<String> {
        if !safe_rel(rel) {
            return None;
        }
        match self {
            Self::Dir(dir) | Self::Config(dir) => std::fs::read_to_string(dir.join(rel)).ok(),
            Self::Embedded { files, prefix } => {
                let key = format!("{prefix}{rel}");
                files
                    .iter()
                    .find(|(path, _)| *path == key)
                    .map(|(_, text)| (*text).to_string())
            }
            Self::Owned(files) => files.get(rel).cloned(),
        }
    }

    /// Whether a file exists at `rel`.
    pub fn is_file(&self, rel: &str) -> bool {
        if !safe_rel(rel) {
            return false;
        }
        match self {
            Self::Dir(dir) | Self::Config(dir) => dir.join(rel).is_file(),
            Self::Embedded { files, prefix } => {
                let key = format!("{prefix}{rel}");
                files.iter().any(|(path, _)| *path == key)
            }
            Self::Owned(files) => files.contains_key(rel),
        }
    }

    /// The names directly under the directory `rel`, sorted: files and
    /// subdirectories. Empty when there is no such directory. An embedded
    /// table has directories only as the paths of its files.
    pub fn list(&self, rel: &str) -> Vec<String> {
        let rel = rel.trim_end_matches('/');
        if !rel.is_empty() && !safe_rel(rel) {
            return Vec::new();
        }
        let mut names = match self {
            Self::Dir(dir) | Self::Config(dir) => std::fs::read_dir(dir.join(rel))
                .map(|entries| {
                    entries
                        .flatten()
                        .filter_map(|entry| entry.file_name().into_string().ok())
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default(),
            Self::Embedded { files, prefix } => {
                let base = if rel.is_empty() {
                    prefix.clone()
                } else {
                    format!("{prefix}{rel}/")
                };
                files
                    .iter()
                    .filter_map(|(path, _)| path.strip_prefix(base.as_str()))
                    .filter_map(|rest| rest.split('/').next())
                    .map(str::to_string)
                    .collect()
            }
            Self::Owned(files) => {
                let base = if rel.is_empty() {
                    String::new()
                } else {
                    format!("{rel}/")
                };
                files
                    .keys()
                    .filter_map(|path| path.strip_prefix(base.as_str()))
                    .filter_map(|rest| rest.split('/').next())
                    .map(str::to_string)
                    .collect()
            }
        };
        names.sort();
        names.dedup();
        names
    }

    fn candidates(&self, module: &str) -> Vec<String> {
        let path = module.replace('.', "/");
        let mut out = vec![format!("lua/{path}.lua"), format!("lua/{path}/init.lua")];
        if matches!(self, PluginRoot::Config(_)) {
            out.push(format!("{path}.lua"));
            out.push(format!("{path}/init.lua"));
        }
        out
    }
}

/// A root with the facts the loader needs: where it came from, and the plugin
/// whose environment its files run in. A root with no plugin is a module
/// root of the user or the project: its files run in the environment of the
/// code that required them (plugins 2.5), so a user module never carries user
/// authority into plugin code.
#[derive(Clone, Debug)]
pub struct ModuleRoot {
    pub root: PluginRoot,
    /// When present, imports use only the immutable files approved by trust.
    pub approved: Option<ApprovedSources>,
    /// `bundled`, `installed`, `user`, `project`, `session`: what `rb.rtp.list`
    /// reports.
    pub origin: String,
    pub plugin: Option<String>,
}

impl ModuleRoot {
    /// A root with no plugin.
    pub fn new(root: PluginRoot, origin: &str) -> Self {
        Self {
            root,
            approved: None,
            origin: origin.to_string(),
            plugin: None,
        }
    }

    pub fn for_plugin(root: PluginRoot, origin: &str, plugin: &str) -> Self {
        Self {
            root,
            approved: None,
            origin: origin.to_string(),
            plugin: Some(plugin.to_string()),
        }
    }

    /// The root as a path, or `bundled:<plugin>` for embedded files.
    pub fn path(&self) -> String {
        match &self.root {
            PluginRoot::Dir(dir) | PluginRoot::Config(dir) => dir.display().to_string(),
            PluginRoot::Embedded { .. } => {
                format!("bundled:{}", self.plugin.as_deref().unwrap_or("core"))
            }
            PluginRoot::Owned(_) => {
                format!("memory:{}", self.plugin.as_deref().unwrap_or("core"))
            }
        }
    }
}

/// Path-bound bytes retained by workspace trust assessment.
pub type ApprovedSources = std::sync::Arc<std::collections::BTreeMap<PathBuf, Vec<u8>>>;

pub(crate) enum Source {
    Approved(PathBuf, Vec<u8>),
    File(PathBuf),
    Text(&'static str),
    Owned(String),
}

pub(crate) struct Found {
    /// The index of the root in the list.
    pub index: usize,
    /// The path under the root.
    pub rel: String,
    pub source: Source,
}

impl Found {
    pub fn read(&self) -> Result<String, String> {
        match &self.source {
            Source::Approved(path, bytes) => String::from_utf8(bytes.clone())
                .map_err(|e| format!("cannot read {}: {e}", path.display())),
            Source::File(path) => std::fs::read_to_string(path)
                .map_err(|e| format!("cannot read {}: {e}", path.display())),
            Source::Text(text) => Ok((*text).to_string()),
            Source::Owned(text) => Ok(text.clone()),
        }
    }

    /// The path a user sees in a message.
    pub fn display(&self) -> String {
        match &self.source {
            Source::File(path) | Source::Approved(path, _) => path.display().to_string(),
            Source::Text(_) | Source::Owned(_) => self.rel.clone(),
        }
    }
}

/// A path that stays under the root: relative, no `..`.
fn safe_rel(rel: &str) -> bool {
    !rel.is_empty()
        && !rel.starts_with('/')
        && rel.split('/').all(|part| !part.is_empty() && part != "..")
}

pub(crate) fn valid_module_name(name: &str) -> bool {
    !name.is_empty()
        && name.split('.').all(|part| {
            !part.is_empty()
                && part
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        })
}

/// Where `module` is under `root`, as a message names it: a path on disk, or
/// the path under an embedded root. `None` when the root has no such module.
pub fn module_file(root: &ModuleRoot, module: &str) -> Option<String> {
    let found = resolve(std::slice::from_ref(root), module).ok()??;
    Some(match found.source {
        Source::Text(_) => format!("{}/{}", root.path(), found.rel),
        _ => found.display(),
    })
}

/// The first file that provides `module`, walking `roots` in order.
pub(crate) fn resolve(roots: &[ModuleRoot], module: &str) -> Result<Option<Found>, String> {
    if !valid_module_name(module) {
        return Err(format!("{module:?} is not a valid module name"));
    }
    for (index, root) in roots.iter().enumerate() {
        for rel in root.root.candidates(module) {
            match &root.root {
                PluginRoot::Dir(dir) | PluginRoot::Config(dir) => {
                    let path = dir.join(&rel);
                    if let Some(approved) = &root.approved {
                        if let Some(bytes) = approved.get(&path) {
                            return Ok(Some(Found {
                                index,
                                rel,
                                source: Source::Approved(path, bytes.clone()),
                            }));
                        }
                        continue;
                    }
                    if path.is_file() {
                        return Ok(Some(Found {
                            index,
                            rel,
                            source: Source::File(path),
                        }));
                    }
                }
                PluginRoot::Embedded { files, prefix } => {
                    let key = format!("{prefix}{rel}");
                    if let Some((_, text)) = files.iter().find(|(path, _)| *path == key) {
                        return Ok(Some(Found {
                            index,
                            rel,
                            source: Source::Text(text),
                        }));
                    }
                }
                PluginRoot::Owned(files) => {
                    if let Some(text) = files.get(&rel) {
                        return Ok(Some(Found {
                            index,
                            rel,
                            source: Source::Owned(text.clone()),
                        }));
                    }
                }
            }
        }
    }
    Ok(None)
}

/// The first file at a path relative to each root, for `rb.rtp.find`. An
/// embedded file has no path on disk: it is reported as
/// `<root path>/<rel>`.
pub(crate) fn find_all(roots: &[ModuleRoot], rel: &str) -> Vec<String> {
    if rel.is_empty() || rel.starts_with('/') || rel.split('/').any(|part| part == "..") {
        return Vec::new();
    }
    let mut out = Vec::new();
    for root in roots {
        match &root.root {
            PluginRoot::Dir(dir) | PluginRoot::Config(dir) => {
                let path = dir.join(rel);
                if path.is_file() {
                    out.push(path.display().to_string());
                }
            }
            PluginRoot::Embedded { files, prefix } => {
                let key = format!("{prefix}{rel}");
                if files.iter().any(|(path, _)| *path == key) {
                    out.push(format!("{}/{rel}", root.path()));
                }
            }
            PluginRoot::Owned(files) => {
                if files.contains_key(rel) {
                    out.push(format!("{}/{rel}", root.path()));
                }
            }
        }
    }
    out
}

/// Install the roots, highest priority first, none of them a plugin's.
pub fn set_runtime_path(lua: &Lua, roots: &[PluginRoot]) -> mlua::Result<()> {
    let roots = roots
        .iter()
        .map(|root| ModuleRoot::new(root.clone(), "module"))
        .collect();
    set_module_roots(lua, roots)
}

/// Install the roots, highest priority first.
pub fn set_module_roots(lua: &Lua, roots: Vec<ModuleRoot>) -> mlua::Result<()> {
    let shared = Shared::of(lua)?;
    *lock(&shared.module_roots) = roots;
    crate::lazy::forget(lua);
    install_searcher(lua)
}

/// Put `root` above every root already installed, as `require` through a
/// config directory the user names ranks above the ones before it.
pub fn prepend_root(lua: &Lua, root: PluginRoot) -> mlua::Result<()> {
    let shared = Shared::of(lua)?;
    lock(&shared.module_roots).insert(0, ModuleRoot::new(root, "module"));
    crate::lazy::forget(lua);
    install_searcher(lua)
}

/// Whether `require(module)` would find a file on the roots now installed.
/// A name that is no valid module name finds none.
pub fn has_module(lua: &Lua, module: &str) -> mlua::Result<bool> {
    Ok(matches!(resolve(&module_roots(lua)?, module), Ok(Some(_))))
}

/// The roots now installed, highest priority first.
pub fn module_roots(lua: &Lua) -> mlua::Result<Vec<ModuleRoot>> {
    Ok(lock(&Shared::of(lua)?.module_roots).clone())
}

/// Make the stock `require` search the roots: `package.searchers` becomes the
/// preload searcher and the runtime-path searcher. Empty `package.path` and
/// `package.cpath` keep a leftover search from reaching the filesystem.
fn install_searcher(lua: &Lua) -> mlua::Result<()> {
    let shared = Shared::of(lua)?;
    if shared.searcher.load(Ordering::Relaxed) {
        return Ok(());
    }
    let Value::Table(package) = lua.globals().get::<Value>("package")? else {
        return Ok(());
    };
    let searchers: Table = package.get("searchers")?;
    let preload: Function = searchers.get(1)?;
    let rtp = lua.create_function(|lua, name: String| {
        let roots = module_roots(lua)?;
        let found = match resolve(&roots, &name) {
            Ok(found) => found,
            Err(message) => return Ok(Value::String(lua.create_string(message)?)),
        };
        let Some(found) = found else {
            let message = match crate::lazy::gone(&name) {
                Some(gone) => gone,
                None => format!("no module '{name}' on the runtime path"),
            };
            return Ok(Value::String(lua.create_string(message)?));
        };
        // A plugin's module runs in the plugin's environment when it has
        // one, as `require` in a plugin script would run it.
        if let Some(plugin) = &roots[found.index].plugin
            && let Some(value) = crate::env::owned_module(lua, plugin, &name, &found)?
        {
            let loader = lua.create_function(move |_, _: MultiValue| Ok(value.clone()))?;
            return Ok(Value::Function(loader));
        }
        // A module of the user's or the project's directory is named for
        // its owner, so what it defines is attributed to the user or the
        // project wherever it is called from.
        // A plugin's module, in a VM that gives plugins no environment, is
        // named as the plugin's entry scripts are, so it is the plugin's.
        let root = &roots[found.index];
        let owner = match (&root.plugin, root.origin.as_str()) {
            (None, "user") => "user:",
            (None, "project") => "project:",
            _ => "",
        };
        let chunk = match (&root.plugin, &found.source) {
            (Some(plugin), _) => crate::plugins::chunk_name(
                crate::plugins::Rank::from_word(&root.origin),
                plugin,
                "",
                &found.rel,
            ),
            (None, Source::File(path) | Source::Approved(path, _)) => {
                format!("@{owner}{}", path.display())
            }
            (None, Source::Text(_) | Source::Owned(_)) => format!("{owner}{}", found.rel),
        };
        let text = found.read().map_err(mlua::Error::RuntimeError)?;
        note_chunk(lua, chunk.trim_start_matches('@'));
        let loader = lua.create_function(move |lua, (name, _): (String, Value)| {
            // The stock `require` marks a module loaded only once it
            // returns: a module that reaches itself first, through `require`
            // or through `rb`, would recurse until the stack overflows.
            let Some(_loading) = Loading::enter(lua, &name) else {
                return Err(mlua::Error::RuntimeError(format!(
                    "loop or previous error loading module '{name}': it reached itself \
                     before it returned"
                )));
            };
            lua.load(&text).set_name(chunk.as_str()).call::<Value>(name)
        })?;
        Ok(Value::Function(loader))
    })?;
    let table = lua.create_table()?;
    table.set(1, preload)?;
    table.set(2, rtp)?;
    package.set("searchers", table)?;
    package.set("path", "")?;
    package.set("cpath", "")?;
    package.set("loadlib", Value::Nil)?;
    shared.searcher.store(true, Ordering::Relaxed);
    Ok(())
}

/// The modules the global `require` is running now.
#[derive(Clone, Default)]
struct Loading(std::sync::Arc<std::sync::Mutex<std::collections::HashSet<String>>>);

impl Loading {
    /// Mark `name` as loading until the guard drops. `None` when it is
    /// loading already.
    fn enter(lua: &Lua, name: &str) -> Option<LoadingGuard> {
        if lua.app_data_ref::<Loading>().is_none() {
            lua.set_app_data(Loading::default());
        }
        let loading = lua.app_data_ref::<Loading>()?.clone();
        if !lock(&loading.0).insert(name.to_string()) {
            return None;
        }
        Some(LoadingGuard {
            loading,
            name: name.to_string(),
        })
    }
}

struct LoadingGuard {
    loading: Loading,
    name: String,
}

impl Drop for LoadingGuard {
    fn drop(&mut self) {
        lock(&self.loading.0).remove(&self.name);
    }
}

/// The chunk names of the modules `require` found, in this VM.
#[derive(Default)]
struct Chunks(std::sync::Mutex<Vec<String>>);

fn note_chunk(lua: &Lua, name: &str) {
    if lua.app_data_ref::<Chunks>().is_none() {
        lua.set_app_data(Chunks::default());
    }
    if let Some(chunks) = lua.app_data_ref::<Chunks>() {
        let mut names = lock(&chunks.0);
        if !names.iter().any(|known| known == name) {
            names.push(name.to_string());
        }
    }
}

/// Lua shows a chunk name of 60 characters or more shortened: `...tail` for a
/// file, `[string "head..."]` for a text. Give an error message the whole
/// names back where `extra` or a module this VM required says which file it
/// was, so a long path still reads `path:12:`.
pub fn expand_chunk_names(lua: &Lua, text: &str, extra: &[&str]) -> String {
    let texts: Vec<String> = extra.iter().map(|s| s.to_string()).collect();
    let mut files = texts.clone();
    if let Some(chunks) = lua.app_data_ref::<Chunks>() {
        files.extend(lock(&chunks.0).iter().cloned());
    }
    expand_with(text, &texts, &files)
}

/// `texts` are the names of chunks loaded from text (`[string "..."]`),
/// `files` the names of file chunks (`...tail`).
fn expand_with(text: &str, texts: &[String], files: &[String]) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while !rest.is_empty() {
        // `[string "head..."]`
        if let Some(inner) = rest
            .strip_prefix("[string \"")
            .and_then(|r| r.find("...\"]").map(|end| (&r[..end], end)))
        {
            let (head, end) = inner;
            let whole = "[string \"".len() + end + "...\"]".len();
            let matches: Vec<&String> = texts.iter().filter(|k| k.starts_with(head)).collect();
            if let [only] = matches.as_slice() {
                out.push_str(&format!("[string \"{only}\"]"));
                rest = &rest[whole..];
                continue;
            }
        }
        // `...tail:12:`
        if let Some(after) = rest.strip_prefix("...") {
            let tail_len = after
                .find(|c: char| c == ':' || c.is_whitespace())
                .unwrap_or(0);
            let tail = &after[..tail_len];
            let numbered = after[tail_len..]
                .strip_prefix(':')
                .is_some_and(|r| r.starts_with(|c: char| c.is_ascii_digit()));
            if numbered && !tail.is_empty() {
                let matches: Vec<&String> = files.iter().filter(|k| k.ends_with(tail)).collect();
                if let [only] = matches.as_slice() {
                    out.push_str(only);
                    rest = &after[tail_len..];
                    continue;
                }
            }
        }
        let mut chars = rest.chars();
        let c = chars.next().unwrap_or_default();
        out.push(c);
        rest = chars.as_str();
    }
    out
}

/// Used by the VM constructor.
pub(crate) fn init(lua: &Lua) -> mlua::Result<()> {
    install_searcher(lua)
}

/// A directory as a root for the user's or the project's modules.
pub fn config_root(dir: &Path) -> PluginRoot {
    PluginRoot::Config(dir.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(dir: &Path, rel: &str, text: &str) {
        let path = dir.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    #[test]
    fn a_dir_root_resolves_under_lua_then_init() {
        let tmp = tempfile::tempdir().unwrap();
        write(tmp.path(), "lua/a/b.lua", "return 1");
        write(tmp.path(), "lua/a/c/init.lua", "return 2");
        write(tmp.path(), "flat.lua", "return 3");
        let roots = [ModuleRoot::new(PluginRoot::Dir(tmp.path().into()), "x")];
        assert_eq!(resolve(&roots, "a.b").unwrap().unwrap().rel, "lua/a/b.lua");
        assert_eq!(
            resolve(&roots, "a.c").unwrap().unwrap().rel,
            "lua/a/c/init.lua"
        );
        assert!(
            resolve(&roots, "flat").unwrap().is_none(),
            "a plugin root has no flat modules"
        );
        assert!(resolve(&roots, "nope").unwrap().is_none());
    }

    #[test]
    fn a_config_root_also_finds_flat_modules_after_lua() {
        let tmp = tempfile::tempdir().unwrap();
        write(tmp.path(), "flat.lua", "return 3");
        write(tmp.path(), "both.lua", "return 'flat'");
        write(tmp.path(), "lua/both.lua", "return 'lua'");
        let roots = [ModuleRoot::new(
            PluginRoot::Config(tmp.path().into()),
            "user",
        )];
        assert_eq!(resolve(&roots, "flat").unwrap().unwrap().rel, "flat.lua");
        assert_eq!(
            resolve(&roots, "both").unwrap().unwrap().rel,
            "lua/both.lua"
        );
    }

    #[test]
    fn the_highest_root_wins() {
        let high = tempfile::tempdir().unwrap();
        let low = tempfile::tempdir().unwrap();
        write(high.path(), "lua/m.lua", "return 'high'");
        write(low.path(), "lua/m.lua", "return 'low'");
        let roots = [
            ModuleRoot::new(PluginRoot::Dir(high.path().into()), "user"),
            ModuleRoot::new(PluginRoot::Dir(low.path().into()), "bundled"),
        ];
        assert_eq!(resolve(&roots, "m").unwrap().unwrap().index, 0);
    }

    #[test]
    fn embedded_files_resolve_by_key() {
        static FILES: &[(&str, &str)] = &[("lua/e/x.lua", "return 'x'")];
        let roots = [ModuleRoot::for_plugin(
            PluginRoot::embedded(FILES),
            "bundled",
            "e",
        )];
        let found = resolve(&roots, "e.x").unwrap().unwrap();
        assert_eq!(found.read().unwrap(), "return 'x'");
        assert_eq!(roots[0].path(), "bundled:e");
    }

    #[test]
    fn an_embedded_directory_of_a_table_resolves_under_its_prefix() {
        static TABLE: &[(&str, &str)] = &[
            ("a/lua/m.lua", "return 'a'"),
            ("b/lua/m.lua", "return 'b'"),
            ("b/plugin.json", "{}"),
            ("b/skills/s/SKILL.md", "---"),
        ];
        let b = PluginRoot::embedded_under(TABLE, "b/");
        let roots = [ModuleRoot::for_plugin(b.clone(), "bundled", "b")];
        assert_eq!(
            resolve(&roots, "m").unwrap().unwrap().read().unwrap(),
            "return 'b'"
        );
        assert_eq!(find_all(&roots, "plugin.json"), ["bundled:b/plugin.json"]);
        assert_eq!(b.read("plugin.json").as_deref(), Some("{}"));
        assert!(b.is_file("skills/s/SKILL.md"));
        assert!(!b.is_file("lua/zzz.lua"));
        assert_eq!(b.list(""), ["lua", "plugin.json", "skills"]);
        assert_eq!(b.list("skills"), ["s"]);
        assert!(b.list("nothing").is_empty());
    }

    #[test]
    fn a_directory_root_reads_lists_and_refuses_escapes() {
        let tmp = tempfile::tempdir().unwrap();
        write(tmp.path(), "plugin.json", "{}");
        write(tmp.path(), "ui/a.lua", "");
        write(tmp.path(), "ui/b.lua", "");
        let root = PluginRoot::Dir(tmp.path().into());
        assert_eq!(root.read("plugin.json").as_deref(), Some("{}"));
        assert_eq!(root.list("ui"), ["a.lua", "b.lua"]);
        assert!(root.is_file("ui/a.lua"));
        assert!(!root.is_file("ui"));
        assert_eq!(root.read("../x"), None);
        assert_eq!(root.read("/etc/passwd"), None);
        assert!(root.list("..").is_empty());
    }

    #[test]
    fn a_module_name_cannot_leave_the_root() {
        let tmp = tempfile::tempdir().unwrap();
        let roots = [ModuleRoot::new(PluginRoot::Dir(tmp.path().into()), "x")];
        for bad in ["", "..", "a..b", "../x", "a/b", ".a", "a.", "a b"] {
            assert!(resolve(&roots, bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn find_all_walks_every_root_in_order_and_refuses_escapes() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        write(a.path(), "themes/t.lua", "");
        write(b.path(), "themes/t.lua", "");
        let roots = [
            ModuleRoot::new(PluginRoot::Dir(a.path().into()), "user"),
            ModuleRoot::new(PluginRoot::Dir(b.path().into()), "bundled"),
        ];
        let found = find_all(&roots, "themes/t.lua");
        assert_eq!(found.len(), 2);
        assert!(found[0].starts_with(&a.path().display().to_string()));
        assert!(find_all(&roots, "../etc/passwd").is_empty());
        assert!(find_all(&roots, "/etc/passwd").is_empty());
    }
}

#[cfg(test)]
mod expand_tests {
    use super::expand_with;

    fn known() -> Vec<String> {
        vec![
            "/very/long/path/to/lua/work/secrets.lua".to_string(),
            "/very/long/path/to/.rustbucket/init.lua".to_string(),
        ]
    }

    #[test]
    fn a_shortened_file_name_gets_its_whole_path_back() {
        assert_eq!(
            expand_with("...ath/to/lua/work/secrets.lua:2: boom", &[], &known()),
            "/very/long/path/to/lua/work/secrets.lua:2: boom"
        );
    }

    #[test]
    fn a_shortened_text_name_gets_its_whole_path_back() {
        assert_eq!(
            expand_with(
                "[string \"/very/long/path/to/.rustbucket/in...\"]:2: boom",
                &known(),
                &[]
            ),
            "[string \"/very/long/path/to/.rustbucket/init.lua\"]:2: boom"
        );
    }

    #[test]
    fn a_text_name_cut_after_the_whole_path_loses_only_its_dots() {
        let texts = vec!["/p/.rustbucket/init.lua".to_string()];
        assert_eq!(
            expand_with(
                "[string \"/p/.rustbucket/init.lua...\"]:2: boom",
                &texts,
                &[]
            ),
            "[string \"/p/.rustbucket/init.lua\"]:2: boom"
        );
    }

    #[test]
    fn a_name_that_fits_two_files_or_none_is_left_alone() {
        let two = vec!["/a/x.lua".to_string(), "/b/x.lua".to_string()];
        assert_eq!(
            expand_with("...x.lua:2: boom", &[], &two),
            "...x.lua:2: boom"
        );
        assert_eq!(
            expand_with("...other.lua:2: boom", &[], &known()),
            "...other.lua:2: boom"
        );
        assert_eq!(
            expand_with("wait... what:", &known(), &known()),
            "wait... what:"
        );
    }
}
