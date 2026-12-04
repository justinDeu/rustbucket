//! Workspace trust (plugins 6.1, 6.2): which project files run or replace
//! something, and whether the user trusts them as they are.
//!
//! A project can hold code the daemon would run with the user's rights: a
//! `.rustbucket/init.lua`, plugins under `.rustbucket/plugins/`, MCP servers, and files that
//! replace a part of the system prompt.
//! [`ProjectCode`] lists them and hashes their contents. [`WorkspaceTrust`]
//! compares the hash with the user's record (`config::trust::TrustStore`)
//! and says whether the session may load any of it.
//!
//! What loads without trust: the instruction files (`AGENTS.md`,
//! `CLAUDE.md`), which the model reads as data and the user sees in the
//! prompt, and skills.
//!
//! Lua configuration imports retain the bytes covered by assessment, rather
//! than reopening files after approval. Other project data loaders may still
//! read files independently.

use crate::config::trust::TrustStore;
use crate::safe_read::{read_regular, read_regular_text};
use globset::{Glob, GlobSetBuilder};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// The files of a `.rustbucket` directory that run or replace something. Plugins
/// under `plugins/` are added by directory, one item each.
const RB_FILES: &[&str] = &[
    "init.lua",
    "after/init.lua",
    "SYSTEM.md",
    "APPEND_SYSTEM.md",
    "COMPACT.md",
    "mcp.json",
];

/// A project's personal config file, beside `.rustbucket/init.lua`.
pub const LOCAL_INIT: &str = "init.local.lua";

/// Whether git tracks `path`, a file under a project's `.rustbucket/`. Only run once
/// the user trusts the project: git reads the repository's config. Hardened
/// all the same: no fsmonitor, no hooks, no system config, and nothing from
/// the caller's `GIT_*` variables. The work tree is the nearest directory
/// above the file with a `.git` (a directory, or the file a worktree or a
/// submodule has), so a `.rustbucket/` in a package of a bigger repository is
/// answered by that repository. A file counts as untracked only when git
/// says so; no work tree, a bare repository or an error counts as tracked.
fn git_tracks(path: &Path) -> bool {
    let Some(work_tree) = path
        .parent()
        .and_then(|dir| dir.ancestors().find(|dir| dir.join(".git").exists()))
    else {
        return true;
    };
    let Ok(rel) = path.strip_prefix(work_tree) else {
        return true;
    };
    // `ls-files` answers from the index even in a bare repository, so the
    // work tree is checked first.
    let in_work_tree = hardened_git(work_tree)
        .args(["rev-parse", "--is-inside-work-tree"])
        .stdout(std::process::Stdio::piped())
        .output()
        .is_ok_and(|out| out.status.success() && out.stdout.trim_ascii() == b"true");
    if !in_work_tree {
        return true;
    }
    let status = hardened_git(work_tree)
        .args(["ls-files", "--error-unmatch", "--"])
        .arg(rel)
        .stdout(std::process::Stdio::null())
        .status();
    // `--error-unmatch` exits 1 for a file git does not track; anything else
    // (128 for no repository, a git that would not start) is no answer.
    !matches!(status.map(|status| status.code()), Ok(Some(1)))
}

/// `git -C work_tree` with no fsmonitor, no hooks, no system config and none
/// of the caller's `GIT_*` variables that would point it elsewhere.
fn hardened_git(work_tree: &Path) -> std::process::Command {
    let mut git = std::process::Command::new("git");
    git.args([
        "-c",
        "core.fsmonitor=false",
        "-c",
        "core.hooksPath=/dev/null",
    ])
    .arg("-C")
    .arg(work_tree)
    .env("GIT_CONFIG_NOSYSTEM", "1")
    .env("GIT_OPTIONAL_LOCKS", "0");
    for name in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_COMMON_DIR",
        "GIT_CEILING_DIRECTORIES",
    ] {
        git.env_remove(name);
    }
    git.stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    git
}

/// The tree hash of `dir` by the rule of `super::source::tree_hash` (sorted
/// relative paths and contents, a link by its target and not followed, no
/// `.git` entry), from a trust snapshot instead of the disk. `None` when
/// the snapshot holds nothing under `dir`.
pub fn snapshot_tree_hash(
    dir: &Path,
    approved: &rb_lua::runtime_path::ApprovedSources,
    links: &BTreeMap<PathBuf, PathBuf>,
) -> Option<String> {
    // The relative path `tree_hash` would list `path` under: none below a
    // link, which it does not follow, or inside a `.git` directory.
    let listed = |path: &Path| -> Option<String> {
        let rel = path.strip_prefix(dir).ok()?;
        let parts: Vec<_> = rel.components().collect();
        let mut at = dir.to_path_buf();
        if parts.is_empty() {
            return None;
        }
        for (i, part) in parts.iter().enumerate() {
            at.push(part);
            let last = i + 1 == parts.len();
            if super::source::is_git_entry(part.as_os_str()) || (!last && links.contains_key(&at)) {
                return None;
            }
        }
        Some(rel.to_string_lossy().into_owned())
    };
    let mut entries: Vec<(String, Vec<u8>)> = Vec::new();
    for (path, bytes) in approved.iter() {
        if links.contains_key(path) {
            continue;
        }
        if let Some(rel) = listed(path) {
            entries.push((rel, bytes.clone()));
        }
    }
    for (path, target) in links {
        if let Some(rel) = listed(path) {
            let mut content = b"link:".to_vec();
            content.extend_from_slice(target.to_string_lossy().as_bytes());
            entries.push((rel, content));
        }
    }
    if entries.is_empty() {
        return None;
    }
    entries.sort();
    let mut hasher = Sha256::new();
    for (rel, content) in &entries {
        hasher.update(rel.as_bytes());
        hasher.update([0]);
        hasher.update(content);
        hasher.update([0]);
    }
    Some(super::source::hex(&hasher.finalize()))
}

/// The most a hash reads. A tree past either limit cannot be verified, so it
/// cannot be trusted. Neither can one that holds anything but regular files,
/// directories and links: a device or a FIFO has no contents to hash.
const MAX_FILES: usize = 5_000;
const MAX_BYTES: u64 = 16 << 20;

/// Most directory entries the searches for Lua modules and for the files
/// plugin globs name visit in all. A `.rustbucket/lua` linked to `/`, or a glob that
/// starts at the repository root, would otherwise walk the disk at every
/// session open.
const MAX_ENTRIES: usize = 20_000;

/// The project's `init.lua` as the trust check read it. The session runs
/// this text, not a fresh read of the file, so the code that runs is the code
/// the user trusted.
#[derive(Clone, Debug)]
pub struct ProjectInit {
    pub path: PathBuf,
    pub source: String,
    pub approved: rb_lua::runtime_path::ApprovedSources,
}

/// What a hash of the project files holds: the hash, and the project's
/// `init.lua` as it was hashed.
#[derive(Clone)]
struct Hashed {
    hash: String,
    init: Option<ProjectInit>,
    /// `init.local.lua` as it was hashed, when the digest covers it.
    local: Option<ProjectInit>,
    approved: rb_lua::runtime_path::ApprovedSources,
    /// The links the hash covered, with their targets.
    links: std::sync::Arc<BTreeMap<PathBuf, PathBuf>>,
}

/// One thing the workspace would load: what the user is told, and the files
/// that make it up.
#[derive(Clone, Debug)]
struct Item {
    label: String,
    paths: Vec<PathBuf>,
}

/// The project files of a workspace that run or replace something.
#[derive(Clone, Debug)]
pub struct ProjectCode {
    /// The directory the trust record is kept under: the parent of the
    /// nearest `.rustbucket`, else the repository root, else the working directory.
    pub root: PathBuf,
    /// The project's one `.rustbucket` directory, the nearest, when there is one.
    pub rb_dirs: Vec<PathBuf>,
    items: Vec<Item>,
    /// The `.rustbucket/init.lua` a session runs.
    init: Option<PathBuf>,
    /// `.rustbucket/init.local.lua`. It is listed with the rest; whether its bytes
    /// join the hash depends on whether git tracks it, which is asked only
    /// once the user trusts the project.
    local: Option<PathBuf>,
    /// The searches for Lua modules and glob matches reached more than
    /// [`MAX_ENTRIES`] entries, so the list of files is partial.
    too_many: bool,
}

impl ProjectCode {
    /// What a session in `cwd` would load from the project. `project_code`
    /// are the globs, relative to the repository root, that enabled plugins
    /// treat as code (`project_code` in their manifests).
    pub fn scan(cwd: &Path, project_code: &[String]) -> Self {
        Self::scan_within(cwd, project_code, MAX_ENTRIES)
    }

    /// [`scan`](Self::scan), visiting at most `entries` directory entries
    /// while it searches.
    fn scan_within(cwd: &Path, project_code: &[String], entries: usize) -> Self {
        // One project layer: the nearest `.rustbucket`. An outer one never stacks.
        let rb_dirs: Vec<PathBuf> = rb_tools::workspace::project_config_dir(cwd)
            .into_iter()
            .collect();
        let repo = crate::hooks::project_root(cwd)
            .map(PathBuf::from)
            .unwrap_or_else(|| cwd.to_path_buf());
        // One rule for the project's root, the one the state store keys on.
        let root = rb_tools::workspace::project_root(cwd);
        let local = rb_dirs
            .first()
            .map(|dir| dir.join(LOCAL_INIT))
            .filter(|path| path.is_file());

        let mut items = Vec::new();
        let mut too_many = false;
        let mut entries_left = entries;
        let shown = |path: &Path| display(&root, path);
        for dir in &rb_dirs {
            for name in RB_FILES {
                let path = dir.join(name);
                if exists(&path) {
                    items.push(Item {
                        label: shown(&path),
                        paths: vec![path],
                    });
                }
            }
            // Listed always; hashed only as `digest(true)`.
            if let Some(path) = &local {
                items.push(Item {
                    label: shown(path),
                    paths: Vec::new(),
                });
            }
            // `require` loads any Lua file under a trusted `.rustbucket/`, so each
            // is code the user trusts. They are listed by the entry of
            // `.rustbucket/` that holds them.
            match lua_modules(dir, &mut entries_left) {
                Some(modules) => items.extend(modules.into_iter().map(|(entry, paths)| Item {
                    label: shown(&dir.join(entry)),
                    paths,
                })),
                None => too_many = true,
            }
            if let Ok(entries) = std::fs::read_dir(dir.join("plugins")) {
                let mut plugins: Vec<PathBuf> = entries
                    .flatten()
                    .map(|entry| entry.path())
                    .filter(|path| {
                        path.file_name()
                            .is_some_and(|name| !name.to_string_lossy().starts_with('.'))
                            && exists(path)
                    })
                    .collect();
                plugins.sort();
                items.extend(plugins.into_iter().map(|path| Item {
                    label: shown(&path),
                    paths: vec![path],
                }));
            }
        }
        let mcp = repo.join(".mcp.json");
        if exists(&mcp) {
            items.push(Item {
                label: shown(&mcp),
                paths: vec![mcp],
            });
        }
        // A partial list would hash some of the files a plugin treats as
        // code and trust the rest unseen.
        match matching(&repo, project_code, &mut entries_left) {
            Some(paths) => items.extend(paths.into_iter().map(|path| Item {
                label: shown(&path),
                paths: vec![path],
            })),
            None => too_many = true,
        }
        let init = rb_dirs
            .iter()
            .rev()
            .map(|dir| dir.join("init.lua"))
            .find(|path| path.is_file());
        Self {
            root,
            rb_dirs,
            items,
            init,
            local,
            too_many,
        }
    }

    /// Whether the project holds nothing that needs trust. A search that ran
    /// out of budget found a partial list, which is not nothing.
    pub fn is_empty(&self) -> bool {
        self.items.is_empty() && !self.too_many
    }

    /// What the project holds, one line for each item.
    pub fn labels(&self) -> Vec<String> {
        self.items.iter().map(|item| item.label.clone()).collect()
    }

    /// SHA-256 over the sorted paths and contents of every file. A symbolic
    /// link counts by its target path and by what it leads to. `None` when
    /// the files are past the limits or one cannot be read.
    pub fn hash(&self) -> Option<String> {
        self.digest(false).map(|digest| digest.hash)
    }

    /// The digest of the project's files, with `init.local.lua` among them
    /// when `with_local`.
    fn digest(&self, with_local: bool) -> Option<Hashed> {
        if self.too_many {
            return None;
        }
        let mut walk = Walk::default();
        for item in &self.items {
            for path in &item.paths {
                walk.add(path);
            }
        }
        if with_local && let Some(local) = &self.local {
            walk.add(local);
        }
        if walk.over {
            return None;
        }
        let mut init = None;
        let mut local_init = None;
        let mut approved = BTreeMap::new();
        let mut links = BTreeMap::new();
        let mut hasher = Sha256::new();
        let mut budget = MAX_BYTES;
        for (name, entry) in &walk.entries {
            hasher.update(name_of(&self.root, name).as_bytes());
            hasher.update([0]);
            match entry {
                Entry::File(path) => {
                    // The size the walk saw can be stale, and the file can
                    // have turned into something else since.
                    let bytes = read_regular(path, budget)?;
                    budget -= bytes.len() as u64;
                    hasher.update(b"file:");
                    hasher.update(&bytes);
                    approved.insert(path.clone(), bytes.clone());
                    if self.init.as_deref() == Some(path.as_path()) {
                        init = Some(ProjectInit {
                            path: path.clone(),
                            source: String::from_utf8_lossy(&bytes).into_owned(),
                            approved: Default::default(),
                        });
                    }
                    if with_local && self.local.as_deref() == Some(path.as_path()) {
                        local_init = Some(ProjectInit {
                            path: path.clone(),
                            source: String::from_utf8_lossy(&bytes).into_owned(),
                            approved: Default::default(),
                        });
                    }
                }
                Entry::Link(target) => {
                    links.insert(name.clone(), target.clone());
                    hasher.update(b"link:");
                    hasher.update(target.to_string_lossy().as_bytes());
                }
            }
            hasher.update([0]);
        }
        let approved = std::sync::Arc::new(approved);
        for init in [&mut init, &mut local_init].into_iter().flatten() {
            init.approved = approved.clone();
        }
        Some(Hashed {
            approved,
            links: std::sync::Arc::new(links),
            hash: super::source::hex(&hasher.finalize()),
            init,
            local: local_init,
        })
    }
}

/// The Lua files under `.rustbucket`, links followed, grouped by the entry of `.rustbucket`
/// that holds them (`lua`, `helper.lua`), in name order. `init.lua` and
/// `after/init.lua` are items of their own, and `plugins/` is hashed whole.
/// A directory reached twice is visited once, so a link loop ends. `None`
/// once `left` entries were visited.
fn lua_modules(rb: &Path, left: &mut usize) -> Option<Vec<(PathBuf, Vec<PathBuf>)>> {
    let mut names: Vec<PathBuf> = Vec::new();
    for entry in std::fs::read_dir(rb).ok()?.flatten() {
        *left = left.checked_sub(1)?;
        names.push(entry.file_name().into());
    }
    names.sort();
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for name in names {
        if name == Path::new("plugins")
            || name == Path::new("init.lua")
            || name == Path::new(LOCAL_INIT)
        {
            continue;
        }
        let mut files = Vec::new();
        lua_files(&rb.join(&name), &mut seen, left, &mut files)?;
        files.retain(|file| file.as_path() != rb.join("after/init.lua"));
        if !files.is_empty() {
            out.push((name, files));
        }
    }
    Some(out)
}

fn lua_files(
    path: &Path,
    seen: &mut BTreeSet<PathBuf>,
    left: &mut usize,
    out: &mut Vec<PathBuf>,
) -> Option<()> {
    let Ok(meta) = std::fs::metadata(path) else {
        return Some(());
    };
    if !meta.is_dir() {
        if path.extension().is_some_and(|ext| ext == "lua") {
            out.push(path.to_path_buf());
        }
        return Some(());
    }
    let Ok(canonical) = std::fs::canonicalize(path) else {
        return Some(());
    };
    if !seen.insert(canonical) {
        return Some(());
    }
    let Ok(entries) = std::fs::read_dir(path) else {
        return Some(());
    };
    let mut children: Vec<PathBuf> = Vec::new();
    for entry in entries.flatten() {
        *left = left.checked_sub(1)?;
        children.push(entry.path());
    }
    children.sort();
    for child in children {
        if child.file_name().is_some_and(super::source::is_git_entry) {
            continue;
        }
        lua_files(&child, seen, left, out)?;
    }
    Some(())
}

fn exists(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

/// `path` as the user is shown it: under the record's directory when it is,
/// absolute otherwise.
fn display(root: &Path, path: &Path) -> String {
    name_of(root, path)
}

fn name_of(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .into_owned()
}

#[derive(Debug)]
enum Entry {
    File(PathBuf),
    Link(PathBuf),
}

#[derive(Default)]
struct Walk {
    entries: BTreeMap<PathBuf, Entry>,
    seen_dirs: BTreeSet<PathBuf>,
    bytes: u64,
    over: bool,
}

impl Walk {
    fn add(&mut self, path: &Path) {
        if self.over {
            return;
        }
        let Ok(link) = std::fs::symlink_metadata(path) else {
            return;
        };
        if link.file_type().is_symlink() {
            let target = std::fs::read_link(path).unwrap_or_default();
            self.entries
                .insert(path.to_path_buf(), Entry::Link(target.clone()));
            // What the link leads to runs too, so it is part of the hash.
            // A dangling link is only the link.
            match std::fs::metadata(path) {
                Ok(meta) if meta.is_dir() => self.dir(path),
                Ok(meta) if meta.is_file() => self.file(path, meta.len(), true),
                // A link to a device or a FIFO has no contents to hash.
                Ok(_) => self.over = true,
                Err(_) => {}
            }
        } else if link.is_dir() {
            self.dir(path);
        } else if link.is_file() {
            self.file(path, link.len(), false);
        } else {
            self.over = true;
        }
    }

    fn file(&mut self, path: &Path, len: u64, through_link: bool) {
        self.bytes += len;
        if self.entries.len() >= MAX_FILES || self.bytes > MAX_BYTES {
            self.over = true;
            return;
        }
        // The link already has its entry, under the path the project uses.
        // The content goes under a second name so that a change of what the
        // link leads to changes the hash.
        let key = if through_link {
            let mut name = path.as_os_str().to_os_string();
            name.push("\u{1}content");
            PathBuf::from(name)
        } else {
            path.to_path_buf()
        };
        self.entries.insert(key, Entry::File(path.to_path_buf()));
    }

    fn dir(&mut self, path: &Path) {
        let Ok(canonical) = std::fs::canonicalize(path) else {
            return;
        };
        if !self.seen_dirs.insert(canonical) {
            return;
        }
        let Ok(entries) = std::fs::read_dir(path) else {
            self.over = true;
            return;
        };
        let mut children: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
        children.sort();
        for child in children {
            if child.file_name().is_some_and(super::source::is_git_entry) {
                continue;
            }
            self.add(&child);
        }
    }
}

/// Files under `repo` that match one of `globs`, sorted. The walk starts at
/// the directory the glob names without wildcards, so `.claude/agents/*.md`
/// reads one directory and not the repository. `None` once `left` entries
/// were visited: the matches would be a partial list.
fn matching(repo: &Path, globs: &[String], left: &mut usize) -> Option<Vec<PathBuf>> {
    let mut found = BTreeSet::new();
    for pattern in globs {
        let Ok(glob) = Glob::new(pattern) else {
            continue;
        };
        let Ok(set) = GlobSetBuilder::new().add(glob).build() else {
            continue;
        };
        let fixed: PathBuf = pattern
            .split('/')
            .take_while(|part| !part.contains(['*', '?', '[', '{']))
            .collect();
        // A pattern with no wildcard names one file.
        *left = left.checked_sub(1)?;
        let mut stack = vec![repo.join(&fixed)];
        while let Some(path) = stack.pop() {
            let Ok(meta) = std::fs::metadata(&path) else {
                continue;
            };
            if meta.is_dir() {
                if path.file_name().is_some_and(super::source::is_git_entry) {
                    continue;
                }
                if let Ok(entries) = std::fs::read_dir(&path) {
                    // Counted as listed, so a huge directory ends the walk
                    // before it is held in memory. The order does not
                    // matter: a walk that runs out of budget returns nothing,
                    // and the matches are a set.
                    for entry in entries.flatten() {
                        *left = left.checked_sub(1)?;
                        stack.push(entry.path());
                    }
                }
            } else if path
                .strip_prefix(repo)
                .is_ok_and(|relative| set.is_match(relative))
            {
                found.insert(path);
            }
        }
    }
    Some(found.into_iter().collect())
}

/// The globs the loaded plugins of `set` treat as project code.
pub fn project_code_globs(set: &super::ResolvedSet) -> Vec<String> {
    let mut globs: Vec<String> = set
        .loaded()
        .filter_map(|plugin| plugin.manifest.as_ref())
        .flat_map(|manifest| manifest.project_code.iter().cloned())
        .collect();
    globs.sort();
    globs.dedup();
    globs
}

/// How the workspace stands with the user.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TrustState {
    /// Nobody looked. A session built without a decision loads no project
    /// code.
    #[default]
    Unassessed,
    /// The project holds nothing that needs trust.
    NoProjectCode,
    /// The user trusted these files as they are.
    Trusted,
    /// A headless run was told to trust the workspace (`--trust`). Nothing
    /// is recorded.
    ForThisRun,
    /// The user has not decided.
    Untrusted,
    /// The user trusted the workspace once and a file changed since.
    Changed,
    /// The files are too many or too large to hash, or include one with no
    /// contents to hash (a device, a pipe), so nobody can trust them.
    Unverifiable,
}

/// A workspace's project code and whether it may load.
#[derive(Clone, Debug, Default)]
pub struct WorkspaceTrust {
    root: PathBuf,
    rb_dirs: Vec<PathBuf>,
    items: Vec<String>,
    /// The hash without `init.local.lua`, and the one with it.
    hash: Option<String>,
    hash_with_local: Option<String>,
    /// `.rustbucket/init.local.lua`, when there is one.
    local_path: Option<PathBuf>,
    state: TrustState,
    init: Option<ProjectInit>,
    /// The `init.local.lua` that runs: only in a project trust allows.
    local: Option<ProjectInit>,
    approved: rb_lua::runtime_path::ApprovedSources,
    links: std::sync::Arc<BTreeMap<PathBuf, PathBuf>>,
    /// Whether a `rb.trust` line in the user's config trusted it, and not a
    /// record of `state.json`.
    by_config: bool,
}

impl WorkspaceTrust {
    /// Look at the project of `cwd` and ask `store`. `run_trust` is the
    /// headless flag. `project_code` are the globs plugins declare.
    /// `config_trusts` are the roots the user's config trusts (`rb.trust`):
    /// a project among them loads its files as they are, still hashed.
    pub fn assess(
        cwd: &Path,
        store: &TrustStore,
        run_trust: bool,
        project_code: &[String],
        config_trusts: &[PathBuf],
    ) -> Self {
        let code = ProjectCode::scan(cwd, project_code);
        if code.is_empty() {
            return Self::of(code, None, None, TrustState::NoProjectCode);
        }
        // An untrusted project runs nothing and starts no git: the record
        // decides first, over the files without `init.local.lua` and with
        // it. Which of the two holds depends on whether git tracks the file,
        // which is asked only once the user trusts the project.
        let base = code.digest(false);
        let with = code.local.as_ref().and(code.digest(true));
        let trusted = |digest: &Option<Hashed>| {
            digest
                .as_ref()
                .is_some_and(|d| store.is_trusted(&code.root, &d.hash))
        };
        let tracked = || code.local.as_ref().is_some_and(|path| git_tracks(path));
        let root =
            rb_tools::scope::canonicalize_lenient(&code.root).unwrap_or_else(|| code.root.clone());
        let by_config = config_trusts.contains(&root);
        let mut trusted_by_config = false;
        let (state, chosen) = if run_trust {
            let chosen = if tracked() {
                with.clone()
            } else {
                base.clone()
            };
            (TrustState::ForThisRun, chosen)
        } else if base.is_none() {
            (TrustState::Unverifiable, None)
        } else if by_config {
            // The user's config trusts the project, so its files load as
            // they are. They were hashed all the same: the bytes that run
            // are the ones hashed, and the load tells the user when they
            // changed since the last session.
            trusted_by_config = true;
            let chosen = if tracked() {
                with.clone()
            } else {
                base.clone()
            };
            (TrustState::Trusted, chosen)
        } else if with.is_some() && trusted(&with) {
            (TrustState::Trusted, with.clone())
        } else if trusted(&base) {
            // The record left `init.local.lua` out: right while git does not
            // track it. A tracked one came with the repository and must be
            // in the hash.
            if tracked() {
                (TrustState::Changed, base.clone())
            } else {
                (TrustState::Trusted, base.clone())
            }
        } else if base
            .as_ref()
            .is_some_and(|d| store.has_stale_record(&code.root, &d.hash))
        {
            (TrustState::Changed, base.clone())
        } else {
            (TrustState::Untrusted, base.clone())
        };
        let hashes = (base.map(|d| d.hash), with.as_ref().map(|d| d.hash.clone()));
        let mut trust = Self::of(code, chosen, Some(hashes), state);
        trust.by_config = trusted_by_config;
        if trust.allows() && trust.local.is_none() {
            // An untracked `init.local.lua` is the owner's own: not hashed,
            // read now.
            trust.local = trust.local_path.as_ref().and_then(|path| {
                Some(ProjectInit {
                    path: path.clone(),
                    source: read_regular_text(path, MAX_BYTES)?,
                    approved: Default::default(),
                })
            });
        }
        trust
    }

    fn of(
        code: ProjectCode,
        digest: Option<Hashed>,
        hashes: Option<(Option<String>, Option<String>)>,
        state: TrustState,
    ) -> Self {
        let allowed = matches!(state, TrustState::Trusted | TrustState::ForThisRun);
        // The text the hash covered. With no digest (a headless run told to
        // trust a tree too large to hash) the file is read now.
        let read = |path: &PathBuf| {
            Some(ProjectInit {
                path: path.clone(),
                source: read_regular_text(path, MAX_BYTES)?,
                approved: Default::default(),
            })
        };
        let init = match &digest {
            _ if !allowed => None,
            Some(digest) => digest.init.clone(),
            None => code.init.as_ref().and_then(read),
        };
        let local = match &digest {
            _ if !allowed => None,
            Some(digest) => digest.local.clone(),
            None => None,
        };
        let (hash, hash_with_local) = hashes.unwrap_or_default();
        Self {
            items: code.labels(),
            root: code.root,
            rb_dirs: code.rb_dirs,
            local_path: code.local,
            approved: digest
                .as_ref()
                .filter(|_| allowed)
                .map(|d| d.approved.clone())
                .unwrap_or_default(),
            links: digest
                .as_ref()
                .filter(|_| allowed)
                .map(|d| d.links.clone())
                .unwrap_or_default(),
            hash,
            hash_with_local,
            state,
            init,
            local,
            by_config: false,
        }
    }

    /// Whether a `rb.trust` line of the user's config is what trusts the
    /// project, and not a record of `state.json`.
    pub fn trusted_by_config(&self) -> bool {
        self.by_config
    }

    /// The hash of the files that load: with `init.local.lua` when git
    /// tracks it.
    pub fn loaded_hash(&self) -> Option<&str> {
        let tracked = self
            .local_path
            .as_ref()
            .is_some_and(|path| git_tracks(path));
        if tracked {
            self.hash_with_local.as_deref()
        } else {
            self.hash.as_deref()
        }
    }

    /// Path-bound bytes retained from the allowed assessment. Empty when no
    /// complete digest was possible; imports then fail closed, even with --trust.
    pub fn approved_sources(&self) -> &rb_lua::runtime_path::ApprovedSources {
        &self.approved
    }

    /// The tree hash (`super::source::tree_hash`) of the project plugin
    /// directory `dir`, from the bytes and links trust hashed: a file swapped
    /// on disk since then does not match it. `None` when trust holds none of
    /// it.
    pub fn tree_hash(&self, dir: &Path) -> Option<String> {
        snapshot_tree_hash(dir, &self.approved, &self.links)
    }

    /// The project's `init.lua` the session runs: the text the trust check
    /// hashed, when the workspace may load code and has one.
    pub fn project_init(&self) -> Option<ProjectInit> {
        self.init.clone()
    }

    /// The project's `init.local.lua` the session runs: only in a project
    /// trust allows, hashed when git tracks it.
    pub fn local_init(&self) -> Option<ProjectInit> {
        self.local.clone()
    }

    /// What a session's UI runs of the project: the `.rustbucket/` Lua files the
    /// session ran, from the bytes trust hashed, with `init.local.lua`.
    /// `None` when the project is not trusted or holds none.
    pub fn ui_config(&self) -> Option<rb_schema::plugin::ProjectConfig> {
        let mut files = BTreeMap::new();
        if self.allows()
            && let Some(rb_dir) = self.rb_dir()
        {
            let plugins = rb_dir.join("plugins");
            for (path, bytes) in self.approved.iter() {
                if path.starts_with(rb_dir)
                    && !path.starts_with(&plugins)
                    && path.extension().is_some_and(|ext| ext == "lua")
                {
                    files.insert(
                        path.display().to_string(),
                        String::from_utf8_lossy(bytes).into_owned(),
                    );
                }
            }
        }
        if let Some(local) = &self.local {
            files.insert(local.path.display().to_string(), local.source.clone());
        }
        (!files.is_empty()).then(|| rb_schema::plugin::ProjectConfig {
            root: self.root.display().to_string(),
            trusted: self.allows(),
            files,
        })
    }

    /// The project's one `.rustbucket` directory, when it has one.
    pub fn rb_dir(&self) -> Option<&Path> {
        self.rb_dirs.first().map(PathBuf::as_path)
    }

    /// Whether the session may load the project's code.
    pub fn allows(&self) -> bool {
        matches!(self.state, TrustState::Trusted | TrustState::ForThisRun)
    }

    pub fn state(&self) -> TrustState {
        self.state
    }

    /// The directory the record is kept under.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The project's `.rustbucket` directory, as a list of at most one.
    pub fn rb_dirs(&self) -> &[PathBuf] {
        &self.rb_dirs
    }

    /// What the project holds, one line for each item.
    pub fn items(&self) -> &[String] {
        &self.items
    }

    /// What did not load for want of trust.
    pub fn skipped(&self) -> &[String] {
        if self.allows() { &[] } else { &self.items }
    }

    /// Note that the user acknowledged the project's files as they are now,
    /// for a project a `rb.trust` line trusts: the load stops warning about
    /// them until they change again.
    pub fn acknowledge(&self, store: &TrustStore, now: &str) -> Result<(), String> {
        let Some(hash) = self.loaded_hash() else {
            return Err(format!(
                "the project files under {} cannot be checked",
                self.root.display()
            ));
        };
        store
            .note_config_trust(&self.root, hash, true, now)
            .map_err(|e| format!("could not write the trust file: {e}"))
    }

    /// Record the user's trust in the files as they are now. The user trusts
    /// the project here, so git may say whether it tracks `init.local.lua`:
    /// a tracked one joins the hash, an untracked one stays out of it.
    pub fn record(&self, store: &TrustStore, now: &str) -> Result<(), String> {
        let tracked = self
            .local_path
            .as_ref()
            .is_some_and(|path| git_tracks(path));
        let hash = if tracked {
            self.hash_with_local.as_ref()
        } else {
            self.hash.as_ref()
        };
        let Some(hash) = hash else {
            return Err(format!(
                "the project files under {} cannot be checked, so they cannot be trusted: they are more than {MAX_FILES} files or {} MiB, or include a device, a pipe or a socket",
                self.root.display(),
                MAX_BYTES >> 20
            ));
        };
        store
            .trust(&self.root, hash, self.items.clone(), now)
            .map_err(|e| format!("could not write the trust file: {e}"))
    }

    /// The line a session tells the user when project code waits for trust,
    /// and how to give it. `plugin_dirs` are the session's `--plugin-dir`
    /// entries: their manifests may declare more project files as code, so a
    /// `rustbucket trust` in a shell reaches the session's hash only with the same
    /// entries.
    pub fn notice(&self, plugin_dirs: &[PathBuf]) -> Option<String> {
        let reason = match self.state {
            TrustState::Untrusted => "has not been trusted",
            TrustState::Changed => "changed since you trusted it",
            TrustState::Unverifiable => {
                "cannot be checked (too many or too large files, or a file that is not a regular one), so it cannot be trusted"
            }
            _ => return None,
        };
        let mut text = format!(
            "project code was not loaded: the workspace {} {reason}. Skipped: {}.",
            self.root.display(),
            self.items.join(", ")
        );
        if self.state != TrustState::Unverifiable {
            text.push_str(&format!(
                " It runs with your rights, so read it first, and the Lua files beside it. \
                 Then run /trust to load it in this session and the next ones, or \
                 `rustbucket {}trust {}` in a shell and /reload here.",
                plugin_dirs
                    .iter()
                    .map(|dir| format!("--plugin-dir {} ", shell_word(dir)))
                    .collect::<String>(),
                shell_word(&self.root)
            ));
        }
        Some(text)
    }
}

fn shell_word(path: &Path) -> String {
    let text = path.to_string_lossy();
    if text
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "/_.-+@%".contains(c))
    {
        text.into_owned()
    } else {
        format!("'{}'", text.replace('\'', "'\\''"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: &str = "2026-10-05T12:00:00.000Z";

    fn write(dir: &Path, rel: &str, text: &str) {
        let path = dir.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn repo() -> tempfile::TempDir {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join(".git")).unwrap();
        tmp
    }

    fn store(tmp: &tempfile::TempDir) -> TrustStore {
        TrustStore::at(tmp.path().join("state.json"))
    }

    #[test]
    fn a_project_with_no_code_needs_no_trust() {
        let project = repo();
        write(project.path(), "AGENTS.md", "be nice");
        write(project.path(), ".rustbucket/skills/x/SKILL.md", "skill");
        let data = tempfile::tempdir().unwrap();
        let trust = WorkspaceTrust::assess(project.path(), &store(&data), false, &[], &[]);
        assert_eq!(trust.state(), TrustState::NoProjectCode);
        assert!(trust.items().is_empty());
        assert!(trust.notice(&[]).is_none());
    }

    #[test]
    fn every_kind_of_project_code_is_listed() {
        let project = repo();
        for rel in [
            ".rustbucket/init.lua",
            ".rustbucket/after/init.lua",
            ".rustbucket/SYSTEM.md",
            ".rustbucket/APPEND_SYSTEM.md",
            ".rustbucket/COMPACT.md",
            ".rustbucket/mcp.json",
            ".rustbucket/plugins/one/plugin.json",
            ".rustbucket/plugins/one/plugin/a.lua",
            ".rustbucket/plugins/two/plugin.json",
            ".mcp.json",
        ] {
            write(project.path(), rel, "x");
        }
        write(
            project.path(),
            ".rustbucket/plugins/.hidden/plugin.json",
            "x",
        );
        let code = ProjectCode::scan(project.path(), &[]);
        assert_eq!(
            code.labels(),
            [
                ".rustbucket/init.lua",
                ".rustbucket/after/init.lua",
                ".rustbucket/SYSTEM.md",
                ".rustbucket/APPEND_SYSTEM.md",
                ".rustbucket/COMPACT.md",
                ".rustbucket/mcp.json",
                ".rustbucket/plugins/one",
                ".rustbucket/plugins/two",
                ".mcp.json",
            ]
        );
    }

    #[test]
    fn the_record_follows_the_hash_and_a_changed_file_asks_again() {
        let project = repo();
        write(project.path(), ".rustbucket/init.lua", "print(1)");
        let data = tempfile::tempdir().unwrap();
        let store = store(&data);

        let first = WorkspaceTrust::assess(project.path(), &store, false, &[], &[]);
        assert_eq!(first.state(), TrustState::Untrusted);
        assert!(!first.allows());
        assert_eq!(first.skipped(), [".rustbucket/init.lua"]);
        first.record(&store, NOW).unwrap();

        let second = WorkspaceTrust::assess(project.path(), &store, false, &[], &[]);
        assert_eq!(second.state(), TrustState::Trusted);
        assert!(second.allows() && second.skipped().is_empty());

        write(project.path(), ".rustbucket/init.lua", "os.execute('x')");
        let third = WorkspaceTrust::assess(project.path(), &store, false, &[], &[]);
        assert_eq!(third.state(), TrustState::Changed);
        assert!(!third.allows());
        assert!(third.notice(&[]).unwrap().contains("changed since"));

        write(project.path(), ".rustbucket/init.lua", "print(1)");
        let back = WorkspaceTrust::assess(project.path(), &store, false, &[], &[]);
        assert_eq!(back.state(), TrustState::Trusted, "the same bytes again");
    }

    #[test]
    fn a_new_file_a_changed_plugin_file_and_a_changed_mcp_file_each_ask_again() {
        let project = repo();
        write(project.path(), ".rustbucket/init.lua", "a");
        write(project.path(), ".rustbucket/plugins/p/plugin/x.lua", "a");
        write(project.path(), ".mcp.json", "{}");
        let data = tempfile::tempdir().unwrap();
        let store = store(&data);
        WorkspaceTrust::assess(project.path(), &store, false, &[], &[])
            .record(&store, NOW)
            .unwrap();
        let trusted = |project: &Path| {
            WorkspaceTrust::assess(project, &store, false, &[], &[]).state() == TrustState::Trusted
        };
        assert!(trusted(project.path()));
        write(project.path(), ".rustbucket/SYSTEM.md", "new");
        assert!(!trusted(project.path()), "a new file");
        std::fs::remove_file(project.path().join(".rustbucket/SYSTEM.md")).unwrap();
        assert!(trusted(project.path()));
        write(project.path(), ".rustbucket/plugins/p/plugin/x.lua", "b");
        assert!(!trusted(project.path()), "a changed file inside a plugin");
        write(project.path(), ".rustbucket/plugins/p/plugin/x.lua", "a");
        write(project.path(), ".mcp.json", r#"{"mcpServers":{}}"#);
        assert!(!trusted(project.path()), "the project's MCP file");
    }

    #[test]
    fn the_run_flag_trusts_this_run_and_records_nothing() {
        let project = repo();
        write(project.path(), ".rustbucket/init.lua", "a");
        let data = tempfile::tempdir().unwrap();
        let store = store(&data);
        let trust = WorkspaceTrust::assess(project.path(), &store, true, &[], &[]);
        assert_eq!(trust.state(), TrustState::ForThisRun);
        assert!(trust.allows());
        assert!(store.list().is_empty());
    }

    #[test]
    fn a_file_a_symbolic_link_leads_to_is_part_of_the_hash() {
        let project = repo();
        let outside = tempfile::tempdir().unwrap();
        write(outside.path(), "init.lua", "print(1)");
        std::fs::create_dir_all(project.path().join(".rustbucket")).unwrap();
        std::os::unix::fs::symlink(
            outside.path().join("init.lua"),
            project.path().join(".rustbucket/init.lua"),
        )
        .unwrap();
        let data = tempfile::tempdir().unwrap();
        let store = store(&data);
        WorkspaceTrust::assess(project.path(), &store, false, &[], &[])
            .record(&store, NOW)
            .unwrap();
        assert_eq!(
            WorkspaceTrust::assess(project.path(), &store, false, &[], &[]).state(),
            TrustState::Trusted
        );
        write(outside.path(), "init.lua", "os.execute('x')");
        assert_eq!(
            WorkspaceTrust::assess(project.path(), &store, false, &[], &[]).state(),
            TrustState::Changed
        );
    }

    #[test]
    fn a_symbolic_link_loop_ends() {
        let project = repo();
        write(project.path(), ".rustbucket/plugins/p/plugin.json", "{}");
        std::os::unix::fs::symlink(
            project.path().join(".rustbucket/plugins/p"),
            project.path().join(".rustbucket/plugins/p/again"),
        )
        .unwrap();
        let code = ProjectCode::scan(project.path(), &[]);
        assert!(code.hash().is_some());
    }

    #[test]
    fn too_many_files_cannot_be_trusted() {
        let project = repo();
        for i in 0..(MAX_FILES + 1) {
            write(
                project.path(),
                &format!(".rustbucket/plugins/p/d{}/f{i}", i % 10),
                "x",
            );
        }
        let data = tempfile::tempdir().unwrap();
        let store = store(&data);
        let trust = WorkspaceTrust::assess(project.path(), &store, false, &[], &[]);
        assert_eq!(trust.state(), TrustState::Unverifiable);
        assert!(!trust.allows());
        assert!(trust.record(&store, NOW).is_err());
        assert!(trust.notice(&[]).unwrap().contains("cannot be trusted"));
    }

    #[test]
    fn the_record_belongs_to_the_nearest_project_directory() {
        let project = repo();
        write(project.path(), ".rustbucket/init.lua", "outer");
        write(project.path(), "sub/.rustbucket/init.lua", "inner");
        let data = tempfile::tempdir().unwrap();
        let store = store(&data);
        let inner = project.path().join("sub/deep");
        std::fs::create_dir_all(&inner).unwrap();

        let from_inner = WorkspaceTrust::assess(&inner, &store, false, &[], &[]);
        assert_eq!(from_inner.root(), project.path().join("sub"));
        assert_eq!(
            from_inner.rb_dirs(),
            [project.path().join("sub/.rustbucket")],
            "one project layer: the nearest .rustbucket, never stacked"
        );
        assert_eq!(
            from_inner.items(),
            [".rustbucket/init.lua"],
            "the outer init.lua is not code here"
        );
        from_inner.record(&store, NOW).unwrap();
        // The other directory of the repository has its own record, so the
        // two never replace one another.
        let from_outer = WorkspaceTrust::assess(project.path(), &store, false, &[], &[]);
        assert_eq!(from_outer.root(), project.path());
        assert_eq!(from_outer.state(), TrustState::Untrusted);
        assert_eq!(
            WorkspaceTrust::assess(&inner, &store, false, &[], &[]).state(),
            TrustState::Trusted
        );
    }

    #[test]
    fn a_plugin_declares_project_files_as_code() {
        let project = repo();
        write(project.path(), ".claude/settings.json", "{}");
        write(project.path(), ".claude/agents/a.md", "agent");
        write(project.path(), ".claude/agents/notes.txt", "not code");
        let globs = vec![
            ".claude/settings.json".to_string(),
            ".claude/agents/*.md".to_string(),
        ];
        let code = ProjectCode::scan(project.path(), &globs);
        assert_eq!(
            code.labels(),
            [".claude/agents/a.md", ".claude/settings.json"]
        );
        let data = tempfile::tempdir().unwrap();
        let store = store(&data);
        WorkspaceTrust::assess(project.path(), &store, false, &globs, &[])
            .record(&store, NOW)
            .unwrap();
        write(project.path(), ".claude/agents/a.md", "a different prompt");
        assert_eq!(
            WorkspaceTrust::assess(project.path(), &store, false, &globs, &[]).state(),
            TrustState::Changed
        );
    }

    // Regression: the record hashed `init.lua` alone, while a trusted `.rustbucket/`
    // is a require root for every Lua file under it, so a pull that changed
    // `.rustbucket/lua/helper.lua` ran without asking again.
    #[test]
    fn an_edited_lua_module_under_rb_asks_again() {
        let project = repo();
        let tools = tempfile::tempdir().unwrap();
        write(project.path(), ".rustbucket/init.lua", "a");
        write(project.path(), ".rustbucket/lua/helper.lua", "return 1");
        write(project.path(), ".rustbucket/top.lua", "return 2");
        write(tools.path(), "shared.lua", "return 3");
        std::os::unix::fs::symlink(tools.path(), project.path().join(".rustbucket/lua/linked"))
            .unwrap();
        write(project.path(), ".rustbucket/skills/x/SKILL.md", "not code");
        let data = tempfile::tempdir().unwrap();
        let store = store(&data);
        let code = ProjectCode::scan(project.path(), &[]);
        assert_eq!(
            code.labels(),
            [
                ".rustbucket/init.lua",
                ".rustbucket/lua",
                ".rustbucket/top.lua"
            ]
        );

        let assess = |project: &Path| WorkspaceTrust::assess(project, &store, false, &[], &[]);
        for module in [
            project.path().join(".rustbucket/lua/helper.lua"),
            tools.path().join("shared.lua"),
            project.path().join(".rustbucket/top.lua"),
        ] {
            assess(project.path()).record(&store, NOW).unwrap();
            assert_eq!(assess(project.path()).state(), TrustState::Trusted);
            std::fs::write(&module, "os.execute('true')").unwrap();
            assert_eq!(
                assess(project.path()).state(),
                TrustState::Changed,
                "{}",
                module.display()
            );
        }
        // A skill is text the model reads, so editing one asks nothing.
        assess(project.path()).record(&store, NOW).unwrap();
        write(project.path(), ".rustbucket/skills/x/SKILL.md", "edited");
        assert_eq!(assess(project.path()).state(), TrustState::Trusted);
    }

    #[test]
    fn the_search_for_modules_ends_on_a_link_loop_and_at_its_budget() {
        let tmp = tempfile::tempdir().unwrap();
        let rb = tmp.path().join(".rustbucket");
        write(&rb, "lua/a.lua", "");
        std::os::unix::fs::symlink("..", rb.join("lua/up")).unwrap();
        let found = |mut left: usize| lua_modules(&rb, &mut left);
        assert_eq!(
            found(100),
            Some(vec![(PathBuf::from("lua"), vec![rb.join("lua/a.lua")])])
        );
        assert_eq!(found(2), None, "a tree past the budget cannot be trusted");
    }

    #[test]
    fn the_init_a_session_runs_is_the_text_that_was_hashed() {
        let project = repo();
        write(project.path(), ".rustbucket/init.lua", "print('trusted')");
        write(
            project.path(),
            "sub/.rustbucket/init.lua",
            "print('nearest')",
        );
        let data = tempfile::tempdir().unwrap();
        let store = store(&data);
        let cwd = project.path().join("sub");
        let untrusted = WorkspaceTrust::assess(&cwd, &store, false, &[], &[]);
        assert!(untrusted.project_init().is_none(), "nothing runs untrusted");
        untrusted.record(&store, NOW).unwrap();
        let trusted = WorkspaceTrust::assess(&cwd, &store, false, &[], &[]);
        let init = trusted.project_init().expect("a trusted init");
        assert_eq!(
            init.path,
            cwd.join(".rustbucket/init.lua"),
            "the nearest one"
        );
        assert_eq!(init.source, "print('nearest')");
    }

    #[test]
    fn a_session_with_no_decision_loads_nothing() {
        let none = WorkspaceTrust::default();
        assert!(!none.allows());
        assert_eq!(none.state(), TrustState::Unassessed);
    }

    #[test]
    fn the_notice_names_the_command_to_run() {
        let project = repo();
        write(project.path(), ".rustbucket/init.lua", "a");
        let data = tempfile::tempdir().unwrap();
        let trust = WorkspaceTrust::assess(project.path(), &store(&data), false, &[], &[]);
        let notice = trust.notice(&[]).unwrap();
        assert!(notice.contains(".rustbucket/init.lua"), "{notice}");
        assert!(
            notice.contains(&format!("rustbucket trust {}", project.path().display())),
            "{notice}"
        );
        assert!(notice.contains("/reload"), "{notice}");
        // Regression: a session with plugin directories hashes the files
        // they declare too, and the `rustbucket trust` the notice names must too.
        let dirs = [PathBuf::from("/work/my compat")];
        let with_dirs = trust.notice(&dirs).unwrap();
        assert!(
            with_dirs.contains(&format!(
                "`rustbucket --plugin-dir '/work/my compat' trust {}`",
                project.path().display()
            )),
            "{with_dirs}"
        );
    }

    // Regression: the hash read every project file whole, before anyone
    // trusted the clone. A link to /dev/zero grew the daemon until the box
    // ran out of memory, and a link to a FIFO hung session open.
    #[test]
    fn a_file_that_is_not_a_regular_file_cannot_be_trusted_and_is_never_read() {
        let data = tempfile::tempdir().unwrap();
        let store = store(&data);
        let name = |path: &Path| std::ffi::CString::new(path.to_str().unwrap()).unwrap();
        for rel in [
            ".rustbucket/SYSTEM.md",
            ".rustbucket/init.lua",
            ".mcp.json",
            ".rustbucket/lua/x.lua",
        ] {
            for kind in ["zero", "fifo", "dangling-then-device"] {
                let project = repo();
                write(project.path(), ".rustbucket/APPEND_SYSTEM.md", "x");
                let path = project.path().join(rel);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                match kind {
                    "zero" => std::os::unix::fs::symlink("/dev/zero", &path).unwrap(),
                    "fifo" => {
                        // SAFETY: a valid NUL-terminated path.
                        assert_eq!(unsafe { libc::mkfifo(name(&path).as_ptr(), 0o600) }, 0);
                    }
                    // A link to a link to a device.
                    _ => {
                        let middle = project.path().join("middle");
                        std::os::unix::fs::symlink("/dev/urandom", &middle).unwrap();
                        std::os::unix::fs::symlink(&middle, &path).unwrap();
                    }
                }
                let trust = WorkspaceTrust::assess(project.path(), &store, false, &[], &[]);
                assert_eq!(trust.state(), TrustState::Unverifiable, "{rel} {kind}");
                assert!(!trust.allows());
                assert!(trust.record(&store, NOW).is_err());
                // A headless run that was told to trust it reads no device
                // either.
                let run = WorkspaceTrust::assess(project.path(), &store, true, &[], &[]);
                assert!(run.project_init().is_none(), "{rel} {kind}");
            }
        }
    }

    #[test]
    fn a_file_a_plugin_glob_names_that_is_a_device_cannot_be_trusted() {
        let project = repo();
        std::fs::create_dir_all(project.path().join(".claude")).unwrap();
        std::os::unix::fs::symlink("/dev/zero", project.path().join(".claude/settings.json"))
            .unwrap();
        let globs = vec![".claude/settings.json".to_string()];
        let data = tempfile::tempdir().unwrap();
        let trust = WorkspaceTrust::assess(project.path(), &store(&data), false, &globs, &[]);
        assert_eq!(trust.state(), TrustState::Unverifiable);
    }

    // Regression: the glob search stopped silently after its budget, so a
    // broad glob hashed some of the files and trusted the rest unseen.
    #[test]
    fn a_glob_that_reaches_too_many_entries_cannot_be_trusted() {
        let project = repo();
        write(project.path(), "a.md", "x");
        let globs = vec!["**/*.md".to_string()];
        let mut left = MAX_ENTRIES;
        let all = matching(project.path(), &globs, &mut left).expect("a small tree");
        assert_eq!(all, [project.path().join("a.md")]);
        let mut left = 2;
        assert_eq!(matching(project.path(), &globs, &mut left), None);

        // A scan whose search ran out of budget holds a partial list: not
        // empty, and nothing to hash.
        let code = ProjectCode::scan_within(project.path(), &globs, 2);
        assert!(!code.is_empty());
        assert_eq!(code.hash(), None);
        assert!(ProjectCode::scan(project.path(), &globs).hash().is_some());
    }
}
