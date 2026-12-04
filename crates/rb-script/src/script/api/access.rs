//! The call-time half of the capabilities (plugins 6.3).
//!
//! A plugin's `rb` view hides the namespaces it did not declare. That catches
//! mistakes, and a plugin calling through another plugin's module would walk
//! round it, so every call is checked again here against the effective owner
//! and, for a plugin under another plugin's root, against both. The user's
//! files, a trusted project's and the host's own Lua pass every check.

use super::authority::Caller;
use super::context::HostContext;
use super::fail;
use mlua::Lua;
use rb_lua::plugin_api::PluginApi;
use rb_schema::plugin::{Access, Capabilities};
use std::collections::VecDeque;
use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};

/// What plugin `plugin` declared. A plugin the VM does not know declared
/// nothing.
pub fn capabilities_of(lua: &Lua, plugin: &str) -> Capabilities {
    PluginApi::of(lua)
        .info(plugin)
        .and_then(|info| serde_json::from_value(info.get("capabilities")?.clone()).ok())
        .unwrap_or_default()
}

/// The value of option `key` of `plugin`, when it is text.
fn option_text(lua: &Lua, plugin: &str, key: &str) -> Option<String> {
    PluginApi::of(lua)
        .opts(plugin)?
        .get(key)?
        .as_str()
        .map(str::to_string)
}

/// A path or host entry of a manifest with its placeholder replaced
/// (plugins 1.2): `$cwd`, `$data`, `$config`, `$home`, `$opt:<key>`. `$cwd` is
/// the session's working directory and every directory added to its
/// workspace, so it can give several. An entry that names something this VM
/// does not know gives none, so it matches nothing.
fn expand(
    lua: &Lua,
    entry: &str,
    plugin: &str,
    context: &HostContext,
    as_path: bool,
    write: bool,
) -> Vec<String> {
    let Some(rest) = entry.strip_prefix('$') else {
        return vec![entry.to_string()];
    };
    if let Some(key) = rest.strip_prefix("opt:") {
        return option_text(lua, plugin, key).into_iter().collect();
    }
    let (name, tail) = rest
        .split_once('/')
        .map_or((rest, ""), |(name, tail)| (name, tail));
    let bases: Vec<PathBuf> = match name {
        "cwd" if !context.dirs.is_empty() => context
            .dirs
            .iter()
            .filter(|dir| dir.writable || !write)
            .map(|dir| dir.path.clone())
            .collect(),
        "cwd" => context.cwd.clone().into_iter().collect(),
        "data" => context.plugin_data(plugin).into_iter().collect(),
        "config" => context.config_dir.clone().into_iter().collect(),
        "home" => context.home.clone().into_iter().collect(),
        _ => Vec::new(),
    };
    if !as_path {
        return Vec::new();
    }
    bases
        .into_iter()
        .map(|base| {
            let base = base.to_string_lossy().into_owned();
            if tail.is_empty() {
                base
            } else {
                format!("{}/{tail}", base.trim_end_matches('/'))
            }
        })
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FsMode {
    Read,
    Write,
}

impl FsMode {
    fn word(self) -> &'static str {
        match self {
            FsMode::Read => "read",
            FsMode::Write => "write",
        }
    }
}

/// One piece of a path being resolved.
enum Piece {
    Root,
    Current,
    Parent,
    Name(OsString),
}

fn pieces(path: &Path) -> Vec<Piece> {
    path.components()
        .map(|component| match component {
            Component::RootDir | Component::Prefix(_) => Piece::Root,
            Component::CurDir => Piece::Current,
            Component::ParentDir => Piece::Parent,
            Component::Normal(name) => Piece::Name(name.to_os_string()),
        })
        .collect()
}

/// `path` with every `..` and symlink resolved, as far as it exists. The part
/// that does not exist yet is kept as written, so the answer says where a
/// write would land. A relative `path` resolves from the process's working
/// directory: callers join it to a base first.
pub fn realpath(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    let mut todo: VecDeque<Piece> = pieces(path).into();
    let mut links = 0;
    while let Some(piece) = todo.pop_front() {
        match piece {
            Piece::Root => out = PathBuf::from("/"),
            Piece::Current => {}
            Piece::Parent => {
                out.pop();
            }
            Piece::Name(name) => {
                out.push(&name);
                let Ok(meta) = std::fs::symlink_metadata(&out) else {
                    continue;
                };
                if !meta.file_type().is_symlink() {
                    continue;
                }
                links += 1;
                if links > 40 {
                    // A loop: leave the rest unresolved. The scope check then
                    // fails on the unresolved text or the open on the loop.
                    out.push("");
                    continue;
                }
                let Ok(target) = std::fs::read_link(&out) else {
                    continue;
                };
                out.pop();
                for piece in pieces(&target).into_iter().rev() {
                    todo.push_front(piece);
                }
            }
        }
    }
    out
}

/// Like [`realpath`], but the last name is kept as it is: the link itself is
/// what `stat`, `remove` and `rename` act on.
pub fn realpath_of_entry(path: &Path) -> PathBuf {
    match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) if !parent.as_os_str().is_empty() => realpath(parent).join(name),
        _ => realpath(path),
    }
}

/// `path` as Lua gave it, made absolute against `base`.
pub fn absolute(path: &str, base: Option<&Path>) -> PathBuf {
    let path = Path::new(path);
    if path.is_absolute() {
        return path.to_path_buf();
    }
    match base {
        Some(base) => base.join(path),
        None => std::env::current_dir().map_or_else(|_| path.to_path_buf(), |cwd| cwd.join(path)),
    }
}

fn lacks(what: &str, plugin: &str, capability: &str) -> mlua::Error {
    fail(
        what,
        format!("plugin {plugin} does not declare the {capability} capability"),
    )
}

/// Whether `resolved` lies inside one of the scopes `access` allows `plugin`.
fn covered(
    lua: &Lua,
    access: &Access,
    plugin: &str,
    context: &HostContext,
    resolved: &Path,
    write: bool,
) -> bool {
    match access {
        Access::None => false,
        Access::Any => true,
        Access::Only(entries) => entries.iter().any(|entry| {
            expand(lua, entry, plugin, context, true, write)
                .iter()
                .any(|scope| resolved.starts_with(realpath(&absolute(scope, None))))
        }),
    }
}

/// Refuse `resolved` (already through [`realpath`]) unless every plugin the
/// call must pass lists a scope that covers it.
pub fn check_fs(
    lua: &Lua,
    caller: &Caller,
    context: &HostContext,
    what: &str,
    mode: FsMode,
    resolved: &Path,
) -> mlua::Result<()> {
    for plugin in caller.plugins() {
        let caps = capabilities_of(lua, plugin);
        let access = match mode {
            FsMode::Read => &caps.fs.read,
            FsMode::Write => &caps.fs.write,
        };
        if access.is_none() {
            return Err(lacks(what, plugin, &format!("fs.{}", mode.word())));
        }
        if !covered(
            lua,
            access,
            plugin,
            context,
            resolved,
            mode == FsMode::Write,
        ) {
            return Err(fail(
                what,
                format!(
                    "plugin {plugin} may not {} {}: no capabilities.fs.{} entry of its manifest \
                     covers it",
                    mode.word(),
                    resolved.display(),
                    mode.word()
                ),
            ));
        }
    }
    Ok(())
}

/// Refuse a program the plugin did not list under `capabilities.process`.
pub fn check_process(lua: &Lua, caller: &Caller, what: &str, program: &str) -> mlua::Result<()> {
    for plugin in caller.plugins() {
        match capabilities_of(lua, plugin).process {
            Access::Any => {}
            Access::None => return Err(lacks(what, plugin, "process")),
            Access::Only(programs) => {
                if !programs.iter().any(|listed| listed == program) {
                    return Err(fail(
                        what,
                        format!(
                            "plugin {plugin} may not start {program:?}: its manifest does not \
                             list it under capabilities.process"
                        ),
                    ));
                }
            }
        }
    }
    Ok(())
}

/// The host name of `url`, lowercased, or of a bare host name.
fn host_of(text: &str) -> Option<String> {
    if let Ok(url) = reqwest::Url::parse(text)
        && let Some(host) = url.host_str()
    {
        return Some(host.to_ascii_lowercase());
    }
    let bare = text.trim().trim_end_matches('/');
    (!bare.is_empty() && !bare.contains('/') && !bare.contains(' '))
        .then(|| bare.split(':').next().unwrap_or(bare).to_ascii_lowercase())
}

/// The hosts the plugins a call must pass allow, for checks that happen
/// after the call has handed over to a task (a redirect).
#[derive(Clone, Debug, Default)]
pub struct NetPolicy {
    /// Per plugin: `None` allows every host, `Some` lists them.
    sets: Vec<(String, Option<Vec<String>>)>,
}

impl NetPolicy {
    /// Why `host` is refused, or nothing.
    pub fn check(&self, host: &str) -> Result<(), String> {
        let host = host.to_ascii_lowercase();
        for (plugin, allowed) in &self.sets {
            if let Some(allowed) = allowed
                && !allowed.contains(&host)
            {
                return Err(format!(
                    "plugin {plugin} may not reach {host}: its manifest does not list it under \
                     capabilities.net"
                ));
            }
        }
        Ok(())
    }
}

/// What the plugins a call must pass allow of the network. Refuses a plugin
/// that declared no `net` at all.
pub fn net_policy(
    lua: &Lua,
    caller: &Caller,
    context: &HostContext,
    what: &str,
) -> mlua::Result<NetPolicy> {
    let mut policy = NetPolicy::default();
    for plugin in caller.plugins() {
        let allowed = match capabilities_of(lua, plugin).net {
            Access::Any => None,
            Access::None => return Err(lacks(what, plugin, "net")),
            Access::Only(entries) => Some(
                entries
                    .iter()
                    .flat_map(|entry| expand(lua, entry, plugin, context, false, false))
                    .filter_map(|value| host_of(&value))
                    .collect(),
            ),
        };
        policy.sets.push((plugin.to_string(), allowed));
    }
    Ok(policy)
}

/// Whether the call may read environment variable `name`. A plugin that
/// declared no `env` capability at all is refused with an error, one that
/// listed other names sees `nil`.
pub fn env_visible(lua: &Lua, caller: &Caller, what: &str, name: &str) -> mlua::Result<bool> {
    for plugin in caller.plugins() {
        match capabilities_of(lua, plugin).env {
            Access::Any => {}
            Access::None => return Err(lacks(what, plugin, "env")),
            Access::Only(names) => {
                if !names.iter().any(|listed| listed == name) {
                    return Ok(false);
                }
            }
        }
    }
    Ok(true)
}

/// Refuse a plugin that did not declare the switch capability `name`
/// (`model`).
pub fn check_switch(lua: &Lua, caller: &Caller, what: &str, name: &str) -> mlua::Result<()> {
    for plugin in caller.plugins() {
        if !super::authority::plugin_capability(lua, plugin, name) {
            return Err(lacks(what, plugin, name));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rb_testing::TestDir;

    #[test]
    fn realpath_resolves_dots_and_links_and_keeps_what_does_not_exist() {
        let dir = TestDir::new();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::create_dir_all(root.join("a/b")).unwrap();
        std::os::unix::fs::symlink(root.join("a/b"), root.join("link")).unwrap();
        assert_eq!(realpath(&root.join("link/../b/x")), root.join("a/b/x"));
        assert_eq!(realpath(&root.join("a/./b/../b")), root.join("a/b"));
        // A link to a place that is not there yet still resolves to it.
        std::os::unix::fs::symlink(root.join("later"), root.join("dangling")).unwrap();
        assert_eq!(realpath(&root.join("dangling/f")), root.join("later/f"));
    }

    #[test]
    fn a_link_in_the_last_place_is_kept_for_entry_operations() {
        let dir = TestDir::new();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::create_dir_all(root.join("real")).unwrap();
        std::os::unix::fs::symlink(root.join("real"), root.join("link")).unwrap();
        assert_eq!(realpath_of_entry(&root.join("link")), root.join("link"));
        assert_eq!(realpath(&root.join("link")), root.join("real"));
    }

    #[test]
    fn a_link_loop_does_not_hang() {
        let dir = TestDir::new();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        std::os::unix::fs::symlink(root.join("b"), root.join("a")).unwrap();
        std::os::unix::fs::symlink(root.join("a"), root.join("b")).unwrap();
        let _ = realpath(&root.join("a/x"));
    }

    #[test]
    fn a_host_is_read_from_a_url_or_a_bare_name() {
        assert_eq!(
            host_of("https://Search.Example.org/x").as_deref(),
            Some("search.example.org")
        );
        assert_eq!(
            host_of("api.example.org").as_deref(),
            Some("api.example.org")
        );
        assert_eq!(
            host_of("api.example.org:8080").as_deref(),
            Some("api.example.org")
        );
        assert_eq!(host_of("not a host"), None);
    }
}
