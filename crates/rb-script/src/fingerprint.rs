//! A cheap hash over the config a VM runs: the user's `init.lua`,
//! `after/init.lua` and `lua/` modules, the project's `.rustbucket/` code and its
//! trust record, and the plugins.
//!
//! A VM keeps the hash of the files it was built from. When the hash of the
//! files on disk differs, the VM is stale. File contents count, not mtimes,
//! so a `touch` changes nothing. A file that does not exist counts too: a
//! `.rustbucket/init.lua` that appears later changes the hash. Symbolic links to
//! regular files count by the content they lead to, so a stow-style config
//! directory is covered.
//!
//! The hash has two halves. [`files_fingerprint`] is taken before a VM
//! builds, so an edit made during the build shows as stale. The plugin half
//! ([`config_fingerprint`]) takes the set the load produced, with the roots
//! its spec named.

use crate::plugins::ProjectCode;
use rb_schema::plugin::PluginInfo;
use sha2::{Digest, Sha256};
use std::path::Path;

/// The files half of the fingerprint.
pub struct FileInputs<'a> {
    /// The user's `init.lua`.
    pub user_init: &'a Path,
    /// The user's config directory: `after/init.lua` and `lua/` modules.
    pub config_dir: &'a Path,
    /// The session's working directory and the globs the plugins treat as
    /// project code. `None` for the daemon VM, which loads no project.
    pub project: Option<(&'a Path, &'a [String])>,
    /// The state file that holds the user's trust records.
    pub state_path: Option<&'a Path>,
}

const MAX_FILES: usize = 5_000;
const MAX_BYTES: u64 = 16 << 20;

/// The hash of the files `inputs` names, in hex.
pub fn files_fingerprint(inputs: &FileInputs<'_>) -> String {
    let mut hasher = Sha256::new();
    let mut part = |label: &str, value: &str| {
        hasher.update(label.as_bytes());
        hasher.update([0]);
        hasher.update(value.as_bytes());
        hasher.update([0]);
    };
    part("init", &file_state(inputs.user_init));
    part(
        "after",
        &file_state(&inputs.config_dir.join("after/init.lua")),
    );
    part("lua", &tree_state(&inputs.config_dir.join("lua")));
    // The values the UI saved over init.lua. The model last chosen is in
    // the same file and loads no VM, so it does not count.
    let saved = rb_lua::settings::read(inputs.config_dir)
        .map(|file| {
            file.get(rb_schema::settings::OPT)
                .cloned()
                .unwrap_or_default()
        })
        .map(|opt| opt.to_string())
        .unwrap_or_else(|error| error);
    part("settings", &saved);
    if let Some((cwd, globs)) = inputs.project {
        let code = ProjectCode::scan(cwd, globs);
        part(
            "project",
            &code.hash().unwrap_or_else(|| "unhashable".to_string()),
        );
        if let Some(rb_dir) = rb_tools::workspace::project_config_dir(cwd) {
            part(
                "local",
                &file_state(&rb_dir.join(crate::plugins::roots::LOCAL_INIT)),
            );
        }
        // /trust changes what loads without touching a file the hash above
        // covers, so the record counts.
        if let Some(state) = inputs.state_path {
            let root = rb_tools::workspace::project_root(cwd);
            let record = crate::config::trust::TrustStore::at(state).record_hash(&root);
            part("trust", record.as_deref().unwrap_or("none"));
        }
    }
    hex(&hasher.finalize())
}

/// The whole fingerprint: `files` (from [`files_fingerprint`]), the plugins
/// the discovery found (`candidates`, by identity, so a plugin directory that
/// appears counts) and the plugins the load kept (`loaded`, by the content of
/// their trees, wherever the spec put them).
pub fn config_fingerprint(files: &str, candidates: &[PluginInfo], loaded: &[PluginInfo]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(files.as_bytes());
    let mut candidates: Vec<(&str, &str)> = candidates
        .iter()
        .map(|p| (p.name.as_str(), p.root.as_str()))
        .collect();
    candidates.sort();
    for (name, root) in candidates {
        hasher.update(format!("\0candidate\0{name}\0{root}").as_bytes());
    }
    let mut loaded: Vec<&PluginInfo> = loaded.iter().collect();
    loaded.sort_by(|a, b| a.name.cmp(&b.name));
    for plugin in loaded {
        let content = if plugin.root.starts_with("bundled:") {
            String::new()
        } else {
            tree_state(Path::new(&plugin.root))
        };
        hasher.update(
            format!(
                "\0plugin\0{}\0{}\0{}\0{content}",
                plugin.name, plugin.version, plugin.root
            )
            .as_bytes(),
        );
    }
    hex(&hasher.finalize())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The content hash of a file (a link is followed), or a fixed word when it
/// is not there.
fn file_state(path: &Path) -> String {
    match std::fs::read(path) {
        Ok(bytes) => hex(&Sha256::digest(&bytes)),
        Err(_) => "absent".to_string(),
    }
}

/// The hash of a directory's relative paths and contents, following links to
/// files and directories. No `.git`. Past the limits, or with a cycle, a
/// fixed word.
fn tree_state(dir: &Path) -> String {
    if !dir.is_dir() {
        return "absent".to_string();
    }
    let mut files = Vec::new();
    let mut bytes = 0;
    let mut depth_left = 32;
    if collect(dir, dir, &mut files, &mut bytes, &mut depth_left).is_none() {
        return "unhashable".to_string();
    }
    files.sort();
    let mut hasher = Sha256::new();
    for (rel, path) in files {
        hasher.update(rel.as_bytes());
        hasher.update([0]);
        match std::fs::read(&path) {
            Ok(content) => hasher.update(&content),
            Err(_) => hasher.update(b"unreadable"),
        }
        hasher.update([0]);
    }
    hex(&hasher.finalize())
}

fn collect(
    root: &Path,
    dir: &Path,
    out: &mut Vec<(String, std::path::PathBuf)>,
    bytes: &mut u64,
    depth_left: &mut usize,
) -> Option<()> {
    if *depth_left == 0 {
        return None;
    }
    *depth_left -= 1;
    for entry in std::fs::read_dir(dir).ok()?.flatten() {
        let path = entry.path();
        if entry.file_name() == ".git" {
            continue;
        }
        // `metadata` follows a link: a link to a file counts by its content.
        let Ok(meta) = std::fs::metadata(&path) else {
            continue;
        };
        if meta.is_dir() {
            collect(root, &path, out, bytes, depth_left)?;
        } else {
            *bytes += meta.len();
            if out.len() >= MAX_FILES || *bytes > MAX_BYTES {
                return None;
            }
            let rel = path.strip_prefix(root).ok()?.to_string_lossy().into_owned();
            out.push((rel, path));
        }
    }
    *depth_left += 1;
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rb_testing::TestDir;

    fn files(init: &Path, dir: &Path) -> String {
        files_fingerprint(&FileInputs {
            user_init: init,
            config_dir: dir,
            project: None,
            state_path: None,
        })
    }

    fn info(name: &str, root: &Path) -> PluginInfo {
        let mut info: PluginInfo = serde_json::from_value(serde_json::json!({
            "name": name, "version": "1", "origin": {"kind": "user"},
            "root": root.display().to_string(), "enabled": true
        }))
        .expect("plugin info");
        info.tree_hash = None;
        info
    }

    #[test]
    fn an_edit_changes_the_fingerprint_and_a_touch_does_not() {
        let dir = TestDir::new();
        let init = dir.path().join("init.lua");
        let absent = files(&init, dir.path());
        std::fs::write(&init, "-- one\n").unwrap();
        let one = files(&init, dir.path());
        assert_ne!(one, absent, "a file that appears counts");
        std::fs::write(&init, "-- one\n").unwrap();
        let file = std::fs::File::options().write(true).open(&init).unwrap();
        file.set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(60))
            .unwrap();
        assert_eq!(files(&init, dir.path()), one);
        std::fs::write(&init, "-- two\n").unwrap();
        assert_ne!(files(&init, dir.path()), one);
    }

    #[test]
    fn after_init_and_lua_modules_count() {
        let dir = TestDir::new();
        let init = dir.path().join("init.lua");
        let base = files(&init, dir.path());
        std::fs::create_dir(dir.path().join("after")).unwrap();
        std::fs::write(dir.path().join("after/init.lua"), "x = 1").unwrap();
        let after = files(&init, dir.path());
        assert_ne!(after, base, "after/init.lua");
        std::fs::create_dir(dir.path().join("lua")).unwrap();
        std::fs::write(dir.path().join("lua/m.lua"), "return 1").unwrap();
        let one = files(&init, dir.path());
        std::fs::write(dir.path().join("lua/m.lua"), "return 2").unwrap();
        assert_ne!(files(&init, dir.path()), one);
    }

    #[test]
    fn saved_settings_count_and_the_saved_model_does_not() {
        let dir = TestDir::new();
        let init = dir.path().join("init.lua");
        let base = files(&init, dir.path());
        let settings = dir.path().join("settings.json");
        std::fs::write(&settings, r#"{"model":{"provider":"a","model":"m"}}"#).unwrap();
        assert_eq!(files(&init, dir.path()), base, "the model loads no VM");
        std::fs::write(&settings, r#"{"opt":{"themes":{"default":"nord"}}}"#).unwrap();
        assert_ne!(files(&init, dir.path()), base);
    }

    #[test]
    fn a_link_to_a_file_counts_by_its_content() {
        let dir = TestDir::new();
        let stow = dir.path().join("stow");
        std::fs::create_dir_all(&stow).unwrap();
        std::fs::write(stow.join("m.lua"), "return 1").unwrap();
        let config = dir.path().join("config");
        std::fs::create_dir_all(config.join("lua")).unwrap();
        std::os::unix::fs::symlink(stow.join("m.lua"), config.join("lua/m.lua")).unwrap();
        let init = config.join("init.lua");
        let one = files(&init, &config);
        std::fs::write(stow.join("m.lua"), "return 2").unwrap();
        assert_ne!(files(&init, &config), one);
    }

    #[test]
    fn a_trust_record_counts() {
        let dir = TestDir::new();
        let project = dir.path().join("p");
        std::fs::create_dir_all(project.join(".rustbucket")).unwrap();
        std::fs::write(project.join(".rustbucket/init.lua"), "x = 1").unwrap();
        let state = dir.path().join("state.json");
        let at = |state: &Path| {
            files_fingerprint(&FileInputs {
                user_init: &dir.path().join("init.lua"),
                config_dir: dir.path(),
                project: Some((&project, &[])),
                state_path: Some(state),
            })
        };
        let before = at(&state);
        let root = rb_tools::workspace::project_root(&project);
        crate::config::trust::TrustStore::at(&state)
            .trust(&root, "abc", vec![], "now")
            .unwrap();
        assert_ne!(at(&state), before);
    }

    #[test]
    fn a_plugin_tree_counts_wherever_its_root_is() {
        let dir = TestDir::new();
        let plugin = dir.path().join("elsewhere/p");
        std::fs::create_dir_all(&plugin).unwrap();
        std::fs::write(plugin.join("a.lua"), "1").unwrap();
        let set = vec![info("p", &plugin)];
        let one = config_fingerprint("f", &[], &set);
        assert_eq!(config_fingerprint("f", &[], &set), one);
        std::fs::write(plugin.join("a.lua"), "2").unwrap();
        assert_ne!(config_fingerprint("f", &[], &set), one);
    }
}
