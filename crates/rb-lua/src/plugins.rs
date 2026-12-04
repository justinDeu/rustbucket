//! The module roots of a resolved plugin set (plugins 2.1 and 2.5).
//!
//! The resolver in `rb_engine::plugins` decides which plugins are in the set
//! and in which order they load. This module turns that list into the roots
//! `require` and `rb.rtp` search: the user's and the project's directories
//! first, then each plugin's, highest origin first.

use crate::runtime_path::{ModuleRoot, PluginRoot};

/// Where a plugin was found, lowest priority first. A plugin at a higher
/// rank replaces a same-named one at a lower rank (plugins 2.1), and its
/// modules shadow those of lower ranks.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Rank {
    Bundled,
    Installed,
    User,
    Project,
    Session,
}

impl Rank {
    /// The rank `word` names. Any other word is the bundled rank: the
    /// runtime's roots and the ones a host made without a rank.
    pub fn from_word(word: &str) -> Rank {
        match word {
            "installed" => Rank::Installed,
            "user" => Rank::User,
            "project" => Rank::Project,
            "session" => Rank::Session,
            _ => Rank::Bundled,
        }
    }

    /// The word `rb.rtp.list` reports.
    pub fn word(self) -> &'static str {
        match self {
            Rank::Bundled => "bundled",
            Rank::Installed => "installed",
            Rank::User => "user",
            Rank::Project => "project",
            Rank::Session => "session",
        }
    }
}

/// The name of the chunk for file `rel` of plugin `name` (plugins 2.5):
/// the scheme says where the plugin came from, and the owner of the chunk is
/// read back from the name. `rev` is the installed revision, empty for any
/// other rank.
///
/// A plugin the user or a project gave by directory has no scheme of its own
/// in plugins 2.5, so it takes the session one: its own directory, named by
/// the plugin.
pub fn chunk_name(rank: Rank, name: &str, rev: &str, rel: &str) -> String {
    use crate::attribution::chunk;
    match rank {
        Rank::Bundled => chunk::bundled(name, rel),
        Rank::Installed => chunk::installed(name, rev, rel),
        Rank::User | Rank::Project | Rank::Session => chunk::session(name, rel),
    }
}

/// The directory of an embedded plugin in the bundle table the binary
/// carries: `runtime/<name>/` for a runtime component, `plugins/<name>/` for
/// a bundled plugin.
pub fn bundle_prefix(origin: &rb_schema::plugin::PluginOrigin, name: &str) -> String {
    let dir = if origin.is_runtime() {
        "runtime"
    } else {
        "plugins"
    };
    format!("{dir}/{name}/")
}

/// One plugin's place on the runtime path.
#[derive(Clone, Debug)]
pub struct PluginModules {
    pub name: String,
    pub rank: Rank,
    pub root: PluginRoot,
}

/// The roots for `require`, highest priority first.
///
/// `config_roots` are the user's config directory and a trusted project's
/// `.rustbucket/`, each with its origin word and highest first. They rank above every
/// plugin, so a user file shadows a shipped module file of the same name, the
/// Neovim rule. Their files never carry user authority into plugin code: the
/// roots name no plugin (plugins 2.5).
///
/// `plugins` is in load order. Among plugins of one rank the one that loads
/// first wins a module path, so a dependency's module is not shadowed by one
/// of its dependents.
pub fn module_roots(
    config_roots: Vec<(PluginRoot, &str)>,
    plugins: &[PluginModules],
) -> Vec<ModuleRoot> {
    let mut out: Vec<ModuleRoot> = config_roots
        .into_iter()
        .map(|(root, origin)| ModuleRoot::new(root, origin))
        .collect();
    let mut ordered: Vec<&PluginModules> = plugins.iter().collect();
    // A stable sort keeps load order inside a rank.
    ordered.sort_by(|a, b| b.rank.cmp(&a.rank));
    out.extend(ordered.into_iter().map(|plugin| {
        ModuleRoot::for_plugin(plugin.root.clone(), plugin.rank.word(), &plugin.name)
    }));
    out
}

/// The modules under `lua/<prefix>/` of `root`, by name: `rb.ui.welcome`
/// for `lua/rb/ui/welcome.lua`, `rb.todo` for `lua/rb/todo/init.lua`.
pub fn modules_under(root: &PluginRoot, prefix: &str) -> Vec<String> {
    fn walk(root: &PluginRoot, dir: &str, name: &str, out: &mut Vec<String>, depth: usize) {
        if depth > 16 {
            return;
        }
        for entry in root.list(dir) {
            let rel = format!("{dir}/{entry}");
            if let Some(stem) = entry.strip_suffix(".lua")
                && root.is_file(&rel)
            {
                out.push(if stem == "init" {
                    name.to_string()
                } else {
                    format!("{name}.{stem}")
                });
            } else if !root.is_file(&rel) {
                walk(root, &rel, &format!("{name}.{entry}"), out, depth + 1);
            }
        }
    }
    let mut out = Vec::new();
    walk(
        root,
        &format!("lua/{}", prefix.replace('.', "/")),
        prefix,
        &mut out,
        0,
    );
    out.sort();
    out.dedup();
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime_path::resolve;
    use std::path::Path;

    fn write(dir: &Path, rel: &str, text: &str) {
        let path = dir.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn plugin(name: &str, rank: Rank, dir: &Path) -> PluginModules {
        PluginModules {
            name: name.to_string(),
            rank,
            root: PluginRoot::Dir(dir.to_path_buf()),
        }
    }

    #[test]
    fn modules_under_a_prefix_are_named_as_require_names_them() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "lua/rb/ui/welcome.lua", "");
        write(dir.path(), "lua/rb/todo/init.lua", "");
        write(dir.path(), "lua/rb/todo/list.lua", "");
        write(dir.path(), "lua/mine/x.lua", "");
        assert_eq!(
            modules_under(&PluginRoot::Dir(dir.path().into()), "rb"),
            ["rb.todo", "rb.todo.list", "rb.ui.welcome"]
        );
    }

    #[test]
    fn config_roots_rank_above_plugins_and_higher_origins_above_lower() {
        let user_cfg = tempfile::tempdir().unwrap();
        let bundled = tempfile::tempdir().unwrap();
        let user = tempfile::tempdir().unwrap();
        let session = tempfile::tempdir().unwrap();
        let roots = module_roots(
            vec![(PluginRoot::Config(user_cfg.path().into()), "user")],
            &[
                plugin("base", Rank::Bundled, bundled.path()),
                plugin("mine", Rank::User, user.path()),
                plugin("dev", Rank::Session, session.path()),
            ],
        );
        let seen: Vec<(&str, Option<&str>)> = roots
            .iter()
            .map(|root| (root.origin.as_str(), root.plugin.as_deref()))
            .collect();
        assert_eq!(
            seen,
            [
                ("user", None),
                ("session", Some("dev")),
                ("user", Some("mine")),
                ("bundled", Some("base")),
            ]
        );
    }

    #[test]
    fn within_a_rank_the_plugin_that_loads_first_wins_a_module() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        write(first.path(), "lua/shared.lua", "return 'first'");
        write(second.path(), "lua/shared.lua", "return 'second'");
        let roots = module_roots(
            Vec::new(),
            &[
                plugin("dep", Rank::Installed, first.path()),
                plugin("app", Rank::Installed, second.path()),
            ],
        );
        let found = resolve(&roots, "shared").unwrap().unwrap();
        assert_eq!(roots[found.index].plugin.as_deref(), Some("dep"));
        assert_eq!(found.read().unwrap(), "return 'first'");
    }

    #[test]
    fn a_user_module_shadows_a_bundled_plugin_module() {
        let cfg = tempfile::tempdir().unwrap();
        let bundled = tempfile::tempdir().unwrap();
        write(cfg.path(), "lua/rb/permissions/modes.lua", "return 'user'");
        write(
            bundled.path(),
            "lua/rb/permissions/modes.lua",
            "return 'shipped'",
        );
        let roots = module_roots(
            vec![(PluginRoot::Config(cfg.path().into()), "user")],
            &[plugin("permissions", Rank::Bundled, bundled.path())],
        );
        let found = resolve(&roots, "rb.permissions.modes").unwrap().unwrap();
        assert_eq!(found.index, 0);
        assert_eq!(found.read().unwrap(), "return 'user'");
    }
}
