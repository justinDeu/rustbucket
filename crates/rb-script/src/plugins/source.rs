//! Where plugin directories come from: a candidate is one directory (or one
//! embedded directory of the bundle table) that may hold a plugin.

use rb_lua::PluginRoot;
use rb_schema::plugin::PluginOrigin;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

/// A directory that may be a plugin, with the place it was found.
#[derive(Clone, Debug)]
pub struct Candidate {
    pub origin: PluginOrigin,
    /// Which root of the origin, from 0: a project has one root per `.rustbucket`
    /// directory, nearest last. Two candidates of one name in one root of
    /// one origin are an error. A later root of an origin shadows an
    /// earlier one.
    pub root_index: u32,
    /// The directory's name: the plugin's name when the manifest gives none.
    pub dir_name: String,
    pub root: PluginRoot,
    /// A path, or `bundled:<name>`, as `PluginInfo.root` reports it.
    pub path: String,
    /// The directory on disk, when there is one. Skills and the tree hash
    /// need it.
    pub dir: Option<PathBuf>,
}

impl Candidate {
    /// The plugin in directory `path`, named after it.
    pub fn dir(origin: PluginOrigin, root_index: u32, path: &Path) -> Self {
        Self {
            origin,
            root_index,
            dir_name: path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default(),
            root: PluginRoot::Dir(path.to_path_buf()),
            path: path.display().to_string(),
            dir: Some(path.to_path_buf()),
        }
    }

    /// The embedded component or plugin `name` of `origin` (`Runtime` or
    /// `Bundled`), the directory of `files` under `runtime/<name>/` or
    /// `plugins/<name>/`.
    pub fn embedded(
        origin: PluginOrigin,
        name: &str,
        files: &'static [(&'static str, &'static str)],
    ) -> Self {
        Self {
            root_index: 0,
            dir_name: name.to_string(),
            root: PluginRoot::embedded_under(files, rb_lua::plugins::bundle_prefix(&origin, name)),
            path: format!("{}:{name}", origin.word()),
            dir: None,
            origin,
        }
    }
}

/// Every directory directly under `dir` as a candidate of `origin`, by name.
/// A name that starts with `.` is not a plugin. A missing `dir` has none.
pub fn scan(origin: &PluginOrigin, root_index: u32, dir: &Path) -> Vec<Candidate> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.is_dir()
                && path
                    .file_name()
                    .is_some_and(|name| !name.to_string_lossy().starts_with('.'))
        })
        .collect();
    paths.sort();
    paths
        .iter()
        .map(|path| Candidate::dir(origin.clone(), root_index, path))
        .collect()
}

/// The runtime components and bundled plugins of a bundle table: paths are
/// `runtime/<name>/<path>` or `plugins/<name>/<path>`.
pub fn bundled(files: &'static [(&'static str, &'static str)]) -> Vec<Candidate> {
    let mut names: Vec<(&str, &str)> = files
        .iter()
        .filter_map(|(path, _)| {
            let (dir, rest) = path.split_once('/')?;
            Some((dir, rest.split_once('/')?.0))
        })
        .collect();
    names.sort_unstable();
    names.dedup();
    names
        .into_iter()
        .filter_map(|(dir, name)| {
            let origin = match dir {
                "runtime" => PluginOrigin::Runtime,
                "plugins" => PluginOrigin::Bundled,
                _ => return None,
            };
            Some(Candidate::embedded(origin, name, files))
        })
        .collect()
}

/// The most a tree hash reads: a directory past these limits is no plugin
/// (someone named a project root), and the hash is left out.
const HASH_MAX_FILES: usize = 5_000;
const HASH_MAX_BYTES: u64 = 16 << 20;

/// SHA-256 over the sorted relative paths and contents of every file under
/// `dir` (plugins 7.4), so a changed file changes the hash. A symbolic link
/// is hashed as its target path and not followed. `None` when the tree is
/// past the limits or cannot be read.
pub fn tree_hash(dir: &Path) -> Option<String> {
    let mut files = Vec::new();
    let mut bytes = 0;
    collect(dir, dir, &mut files, &mut bytes)?;
    files.sort();
    let mut hasher = Sha256::new();
    for (rel, path) in &files {
        hasher.update(rel.as_bytes());
        hasher.update([0]);
        let link = std::fs::symlink_metadata(path).ok()?;
        if link.file_type().is_symlink() {
            hasher.update(b"link:");
            hasher.update(std::fs::read_link(path).ok()?.to_string_lossy().as_bytes());
        } else {
            hasher.update(std::fs::read(path).ok()?);
        }
        hasher.update([0]);
    }
    Some(hex(&hasher.finalize()))
}

/// Whether a directory entry named `name` is git's: a `.git` directory, or
/// the `.git` file of a worktree or a submodule. The tree hash and the trust
/// walk both skip it, so they list the same files.
pub(crate) fn is_git_entry(name: &std::ffi::OsStr) -> bool {
    name == ".git"
}

fn collect(
    root: &Path,
    dir: &Path,
    out: &mut Vec<(String, PathBuf)>,
    bytes: &mut u64,
) -> Option<()> {
    for entry in std::fs::read_dir(dir).ok()?.flatten() {
        let path = entry.path();
        let kind = entry.file_type().ok()?;
        if is_git_entry(&entry.file_name()) {
            continue;
        }
        if kind.is_dir() {
            collect(root, &path, out, bytes)?;
        } else {
            *bytes += entry.metadata().ok()?.len();
            if out.len() >= HASH_MAX_FILES || *bytes > HASH_MAX_BYTES {
                return None;
            }
            let rel = path.strip_prefix(root).ok()?.to_string_lossy().into_owned();
            out.push((rel, path));
        }
    }
    Some(())
}

/// Lowercase hex of `bytes`.
pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// SHA-256 of `text`, in hex.
pub fn sha256_hex(text: &[u8]) -> String {
    hex(&Sha256::digest(text))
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
    fn scan_lists_directories_by_name_and_skips_files_and_dot_names() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join("beta")).unwrap();
        std::fs::create_dir(tmp.path().join("alpha")).unwrap();
        std::fs::create_dir(tmp.path().join(".hidden")).unwrap();
        write(tmp.path(), "file.txt", "x");
        let found = scan(&PluginOrigin::User, 0, tmp.path());
        let names: Vec<&str> = found.iter().map(|c| c.dir_name.as_str()).collect();
        assert_eq!(names, ["alpha", "beta"]);
        assert!(found[0].dir.is_some());
        assert!(scan(&PluginOrigin::User, 0, &tmp.path().join("nope")).is_empty());
    }

    #[test]
    fn a_bundle_table_has_one_candidate_per_component_and_plugin() {
        static TABLE: &[(&str, &str)] = &[
            ("plugins/b/plugin.json", "{}"),
            ("runtime/a/lua/x.lua", ""),
            ("runtime/a/plugin.json", "{\"name\":\"a\"}"),
            ("loose.txt", ""),
            ("other/c/plugin.json", "{}"),
        ];
        let found = bundled(TABLE);
        let names: Vec<(&str, &str)> = found
            .iter()
            .map(|c| (c.dir_name.as_str(), c.path.as_str()))
            .collect();
        assert_eq!(names, [("b", "bundled:b"), ("a", "runtime:a")]);
        assert_eq!(found[0].origin, PluginOrigin::Bundled);
        assert_eq!(found[1].origin, PluginOrigin::Runtime);
        assert_eq!(
            found[1].root.read("plugin.json").as_deref(),
            Some("{\"name\":\"a\"}")
        );
    }

    #[test]
    fn the_tree_hash_follows_content_and_paths_and_skips_git() {
        let one = tempfile::tempdir().unwrap();
        let two = tempfile::tempdir().unwrap();
        for dir in [one.path(), two.path()] {
            write(dir, "plugin.json", "{}");
            write(dir, "plugin/a.lua", "print(1)");
            write(dir, ".git/HEAD", "ref");
        }
        let hash = tree_hash(one.path()).unwrap();
        assert_eq!(hash.len(), 64);
        assert_eq!(
            tree_hash(two.path()).unwrap(),
            hash,
            "same files, same hash"
        );
        write(two.path(), ".git/HEAD", "another ref");
        assert_eq!(tree_hash(two.path()).unwrap(), hash, ".git does not count");
        write(two.path(), "plugin/a.lua", "print(2)");
        assert_ne!(tree_hash(two.path()).unwrap(), hash, "a changed file does");
        write(one.path(), "plugin/b.lua", "print(1)");
        assert_ne!(tree_hash(one.path()).unwrap(), hash, "an added file does");
    }

    #[test]
    fn a_huge_tree_has_no_hash() {
        let tmp = tempfile::tempdir().unwrap();
        for i in 0..(HASH_MAX_FILES + 1) {
            write(tmp.path(), &format!("d{}/f{i}", i % 10), "x");
        }
        assert_eq!(tree_hash(tmp.path()), None);
    }
}
