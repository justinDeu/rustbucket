//! Workspace roots and path scope for the file tools.
//!
//! A session works in its working directory plus any extra roots the user
//! added. File tools resolve every path to a canonical one and accept it only
//! inside a root that allows the access. This module is the one place that
//! knows how: the tools resolve with it, the permission layer asks it which
//! paths of a call fall outside, and the tool runner hands it the grants.

use anyhow::{Result, anyhow};
use rb_schema::tool::{PermissionParamSpec, ToolDescriptor};
use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};

// The persisted root types live in `rb_schema` with the session record
// that stores them, and the access and need types with the held tools that
// carry them.
pub use rb_schema::approval::{PathAccess, ScopeNeed};
pub use rb_schema::session::{RootAccess, WorkspaceRoot};

/// The directories a session's file tools may use. Built once per turn from
/// the session record.
#[derive(Clone, Debug)]
pub struct ScopeRoots {
    cwd: PathBuf,
    read: Vec<PathBuf>,
    write: Vec<PathBuf>,
    /// The session's plan file, canonical. Its directory is a read and write
    /// root. Which calls may use the file is the permission mode's decision.
    plan_file: Option<PathBuf>,
    /// The directory of the plan file, canonical as far as it exists. It is
    /// made when the file is first written, so it may not exist yet and is
    /// judged here, not through `read` and `write`, which skip a directory
    /// that is not there.
    plan_dir: Option<PathBuf>,
    /// The zones the session's file tools refuse writes in: every real
    /// workspace an ancestor's isolated copy was made from. See
    /// [`WriteRefusals`].
    write_refusals: WriteRefusals,
}

/// The part of an isolated child's parent workspace its file tools refuse to
/// write: the real tree the child's copy was made from. The real root stays a
/// read root, so reads are silent; a write is refused outright, naming the
/// path mapped into the child's own workspace, because approving a write into
/// the real tree is exactly what isolation must never allow.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct WriteRefusal {
    /// The parent's real workspace root, canonical.
    pub real_root: PathBuf,
    /// The child's private copy of it, the child's working directory.
    pub workspace: PathBuf,
}

impl WriteRefusal {
    /// The child's copy of `canonical`, a path inside `real_root`.
    pub fn mapped(&self, canonical: &Path) -> Option<PathBuf> {
        canonical
            .strip_prefix(&self.real_root)
            .ok()
            .map(|rest| self.workspace.join(rest))
    }
}

/// Every zone a session's file tools refuse writes in. An isolated child
/// works in its own copy and refuses its parent's real tree; the children it
/// starts inherit that refusal and add their own, so no descendant of an
/// isolated child can write up the tree into a workspace it copied, however
/// many levels down it runs and whatever its mode would allow.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct WriteRefusals(pub Vec<WriteRefusal>);

impl WriteRefusals {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The refusal message for a write to `raw`, when it lands inside one of
    /// the zones. The first zone that holds the path answers; `cwd` is the
    /// session the call runs in.
    pub fn message_for(&self, raw: &str, cwd: &Path) -> Option<String> {
        let canonical = canonicalize_lenient(&absolute(raw, cwd))?;
        let zone = self
            .0
            .iter()
            .find(|zone| zone.mapped(&canonical).is_some())?;
        let mapped = zone.mapped(&canonical)?;
        Some(format!(
            "refused: {} is in this child's parent workspace {}, which it may read but \
             not write. Work in your own workspace instead: {}",
            canonical.display(),
            zone.real_root.display(),
            mapped.display(),
        ))
    }
}

impl ScopeRoots {
    /// `spill_dir` is the session's tool-output directory: always readable,
    /// never writable by the file tools.
    pub fn new(cwd: &Path, roots: &[WorkspaceRoot], spill_dir: Option<&Path>) -> Self {
        let mut read: Vec<PathBuf> = spill_dir.map(Path::to_path_buf).into_iter().collect();
        let mut write = Vec::new();
        for root in roots {
            let path = PathBuf::from(&root.path);
            read.push(path.clone());
            if root.access == RootAccess::ReadWrite {
                write.push(path);
            }
        }
        Self {
            cwd: std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf()),
            read,
            write,
            plan_file: None,
            plan_dir: None,
            write_refusals: WriteRefusals::default(),
        }
    }

    /// These roots with the session's plan file reachable: its directory
    /// becomes a read and write root. Does nothing for a path without a
    /// directory.
    pub fn with_plan_file(mut self, plan: &crate::plan::PlanFile) -> Self {
        if let Some(dir) = plan.dir() {
            self.read.push(dir.to_path_buf());
            self.write.push(dir.to_path_buf());
        }
        // The file's own name is never resolved: a plan path that is a link
        // elsewhere is not the plan file, so a call through it is judged by
        // where it lands.
        self.plan_file = plan
            .path()
            .parent()
            .and_then(canonicalize_lenient)
            .zip(plan.path().file_name())
            .map(|(dir, name)| dir.join(name))
            .or_else(|| canonicalize_lenient(plan.path()));
        self.plan_dir = plan.dir().and_then(canonicalize_lenient);
        self
    }

    /// Make the plan file's directory when `raw`, a path as a tool got it,
    /// names the plan file. The directory of a session that never plans is
    /// never made.
    pub fn make_plan_dir_for(&self, raw: &str, cwd: &Path) -> std::io::Result<()> {
        let Some(plan) = self.plan_file.as_deref() else {
            return Ok(());
        };
        if canonicalize_lenient(&absolute(raw, cwd)).as_deref() != Some(plan) {
            return Ok(());
        }
        match plan.parent() {
            Some(dir) => std::fs::create_dir_all(dir),
            None => Ok(()),
        }
    }

    /// The canonical path of the session's plan file, when it has one.
    pub fn plan_file(&self) -> Option<&Path> {
        self.plan_file.as_deref()
    }

    /// Roots the read-only tools may use besides the working directory.
    pub fn read_roots(&self) -> &[PathBuf] {
        &self.read
    }

    /// Roots the write tools may use besides the working directory.
    pub fn write_roots(&self) -> &[PathBuf] {
        &self.write
    }

    /// These roots with `read` added to the readable ones and `write` to the
    /// writable ones: the roots of one call, with the directories settled
    /// for it.
    pub fn with_extra(&self, read: &[PathBuf], write: &[PathBuf]) -> Self {
        let mut roots = self.clone();
        roots.read.extend_from_slice(read);
        roots.write.extend_from_slice(write);
        roots
    }

    /// These roots with the write refusal zones of an isolated child: every
    /// real workspace its ancestors copied stays readable, and every write
    /// into one of them is refused.
    pub fn with_write_refusals(mut self, refusals: WriteRefusals) -> Self {
        self.write_refusals = refusals;
        self
    }

    /// The refusal message for a write to `raw`, when it lands inside a zone
    /// this session refuses writes in. `cwd` is the session the call runs in.
    pub fn write_refusal_for(&self, raw: &str, cwd: &Path) -> Option<String> {
        self.write_refusals.message_for(raw, cwd)
    }

    /// Whether the canonical `path` is inside the working directory or a root
    /// that allows `access`. A root that cannot be canonicalized does not
    /// exist, so nothing is inside it.
    pub fn allows(&self, path: &Path, access: PathAccess) -> bool {
        if path.starts_with(&self.cwd) {
            return true;
        }
        if self
            .plan_dir
            .as_ref()
            .is_some_and(|dir| path.starts_with(dir))
        {
            return true;
        }
        let roots = match access {
            PathAccess::Read => &self.read,
            PathAccess::Write => &self.write,
        };
        roots
            .iter()
            .filter_map(|root| std::fs::canonicalize(root).ok())
            .any(|root| path.starts_with(&root))
    }
}

/// What [`merge_root`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RootChange {
    /// A new root was added.
    Added,
    /// A read-only root became read and write.
    Widened,
    /// Nothing changed: the directory was already in the workspace with at
    /// least this access.
    Covered,
}

/// Add `dir`, a canonical directory, to `roots` with `access`, unless the
/// working directory `cwd` or an existing root already covers it. A read-only
/// root for the same directory is widened rather than duplicated.
pub fn merge_root(
    roots: &mut Vec<WorkspaceRoot>,
    cwd: &Path,
    dir: &Path,
    access: RootAccess,
) -> RootChange {
    if dir.starts_with(cwd) {
        return RootChange::Covered;
    }
    let covers = |root: &WorkspaceRoot| {
        dir.starts_with(&root.path)
            && (root.access == RootAccess::ReadWrite || access == RootAccess::Read)
    };
    if roots.iter().any(covers) {
        return RootChange::Covered;
    }
    let path = dir.to_string_lossy().to_string();
    if let Some(existing) = roots.iter_mut().find(|root| root.path == path) {
        existing.access = RootAccess::ReadWrite;
        return RootChange::Widened;
    }
    roots.push(WorkspaceRoot { path, access });
    RootChange::Added
}

/// Expand a leading `~` or `~/` to the home directory. Other input is
/// returned unchanged, including `~user`.
pub fn expand_home(raw: &str) -> PathBuf {
    expand_home_in(raw, std::env::var_os("HOME").as_deref())
}

/// [`expand_home`] against a home the caller names, so a test states its
/// own instead of reading the host's. An unset or empty home leaves the
/// input unchanged.
pub(crate) fn expand_home_in(raw: &str, home: Option<&std::ffi::OsStr>) -> PathBuf {
    let home = home.filter(|h| !h.is_empty());
    if raw == "~" {
        if let Some(home) = home {
            return PathBuf::from(home);
        }
    } else if let Some(rest) = raw.strip_prefix("~/")
        && let Some(home) = home
    {
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(raw)
}

/// The absolute form of a path as a user or model typed it: whitespace
/// trimmed, `~` expanded, relative paths joined to `cwd`. Nothing is resolved
/// on disk.
pub fn absolute(raw: &str, cwd: &Path) -> PathBuf {
    let path = expand_home(raw.trim());
    if path.is_absolute() {
        path
    } else {
        cwd.join(path)
    }
}

/// Canonicalize `path`, which may not exist yet. The deepest ancestor that
/// exists is canonicalized, so symlinks in it are resolved, and the missing
/// rest is appended with `.` and `..` applied lexically. A path whose first
/// missing component is a dangling symlink has no honest answer and returns
/// `None`.
pub fn canonicalize_lenient(path: &Path) -> Option<PathBuf> {
    if let Ok(canonical) = std::fs::canonicalize(path) {
        return Some(canonical);
    }
    let components: Vec<Component<'_>> = path.components().collect();
    for split in (1..components.len()).rev() {
        let prefix: PathBuf = components[..split].iter().collect();
        let Ok(mut base) = std::fs::canonicalize(&prefix) else {
            continue;
        };
        if let Some(Component::Normal(name)) = components.get(split) {
            // An entry that exists but did not resolve is a dangling link.
            if prefix.join(name).symlink_metadata().is_ok() {
                return None;
            }
        }
        let mut rest: Vec<OsString> = Vec::new();
        for component in &components[split..] {
            match component {
                Component::Normal(name) => rest.push((*name).to_os_string()),
                Component::ParentDir => {
                    if rest.pop().is_none() {
                        base.pop();
                    }
                }
                Component::CurDir | Component::RootDir | Component::Prefix(_) => {}
            }
        }
        return Some(base.join(rest.iter().collect::<PathBuf>()));
    }
    None
}

/// The model-facing error for a path outside the workspace. It says what is
/// wrong and what the user can do, since the model cannot widen the scope.
pub fn outside_workspace_message(path: &Path) -> String {
    let dir = if path.is_dir() {
        path
    } else {
        path.parent().unwrap_or(path)
    };
    format!(
        "path is outside the workspace: {}. The user can add the directory with /add-dir {}.",
        path.display(),
        dir.display()
    )
}

/// Resolve `raw` to a canonical path that exists, inside `cwd` or one of
/// `roots`. Relative paths resolve against `cwd`. The check runs on canonical
/// paths on both sides, so `..` and symlinks cannot leave a root.
pub fn resolve_existing(raw: &str, cwd: &Path, roots: &[PathBuf]) -> Result<PathBuf> {
    if raw.trim().is_empty() {
        return Err(anyhow!("path cannot be empty"));
    }
    // Canonicalize cwd so the scope check compares like with like: a
    // symlinked cwd component would otherwise reject an in-scope target.
    let cwd = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let abs = absolute(raw, &cwd);
    let canonical =
        std::fs::canonicalize(&abs).map_err(|e| anyhow!("cannot resolve path {}: {}", raw, e))?;
    if crate::locked_paths::is_held(&canonical) {
        return Err(anyhow!(
            "path is a lock file this process holds: {}. Opening it here would let the lock go.",
            raw
        ));
    }
    if inside(&canonical, &cwd, roots) {
        Ok(canonical)
    } else {
        Err(anyhow!(outside_workspace_message(&canonical)))
    }
}

/// Resolve the directory holding a write target and return the full target
/// path. The file may not exist yet, so the parent is canonicalized and must
/// exist inside `cwd` or one of `roots`. Returns `canonical_parent/file_name`.
pub fn resolve_parent(raw: &str, cwd: &Path, roots: &[PathBuf]) -> Result<PathBuf> {
    if raw.trim().is_empty() {
        return Err(anyhow!("path cannot be empty"));
    }
    let cwd = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let abs = absolute(raw, &cwd);
    let parent = abs.parent().unwrap_or(&abs);
    let canonical_parent = std::fs::canonicalize(parent)
        .map_err(|_| anyhow!("parent directory does not exist: {}", parent.display()))?;
    if !inside(&canonical_parent, &cwd, roots) {
        return Err(anyhow!(outside_workspace_message(&canonical_parent)));
    }
    let file_name = abs
        .file_name()
        .ok_or_else(|| anyhow!("path has no file name component"))?;
    let target = canonical_parent.join(file_name);
    if crate::locked_paths::is_held(&target) {
        return Err(anyhow!(
            "path is a lock file this process holds: {}. Opening it here would let the lock go.",
            raw
        ));
    }
    Ok(target)
}

/// Whether `canonical` is inside the canonical `cwd` or any of `roots`.
pub fn inside(canonical: &Path, cwd: &Path, roots: &[PathBuf]) -> bool {
    canonical.starts_with(cwd)
        || roots
            .iter()
            .filter_map(|root| std::fs::canonicalize(root).ok())
            .any(|root| canonical.starts_with(&root))
}

/// The paths of a call to `descriptor` with `args` that lie outside every
/// root allowing the access, one entry per directory and access. Only the
/// tool's declared path parameters count: the shell tool declares none.
pub fn scope_needs(
    descriptor: &ToolDescriptor,
    args: &serde_json::Value,
    cwd: &Path,
    roots: &ScopeRoots,
) -> Vec<ScopeNeed> {
    let mut needs: Vec<ScopeNeed> = Vec::new();
    for spec in &descriptor.permission.params {
        let PermissionParamSpec::Path { name, access } = spec else {
            continue;
        };
        let Some(raw) = args
            .get(name)
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|raw| !raw.is_empty())
        else {
            continue;
        };
        let access = PathAccess::from_spec(access);
        let abs = absolute(raw, cwd);
        let dir = match canonicalize_lenient(&abs) {
            Some(canonical) if roots.allows(&canonical, access) => continue,
            Some(canonical) if canonical.is_dir() => canonical,
            Some(canonical) => canonical
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or(canonical),
            // A dangling link, which every file tool refuses with its own
            // error. Ask about the directory it was named in, unless that is
            // already open: approving the workspace itself would change
            // nothing.
            None => {
                let parent = abs.parent().map(Path::to_path_buf).unwrap_or(abs);
                let parent = canonicalize_lenient(&parent).unwrap_or(parent);
                if roots.allows(&parent, access) {
                    continue;
                }
                parent
            }
        };
        let need = ScopeNeed {
            dir,
            access,
            path: raw.to_string(),
        };
        if !needs
            .iter()
            .any(|n| n.dir == need.dir && n.access == need.access)
        {
            needs.push(need);
        }
    }
    needs
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::read_file::ReadFileTool;
    use crate::write_file::WriteFileTool;
    use crate::{Tool, ToolContext};
    use serde_json::json;
    use tempfile::TempDir;

    fn read_tool() -> ReadFileTool {
        ReadFileTool::new()
    }

    struct Tree {
        _dir: TempDir,
        cwd: PathBuf,
        other: PathBuf,
    }

    fn tree() -> Tree {
        let dir = tempfile::tempdir().expect("tempdir");
        let base = std::fs::canonicalize(dir.path()).expect("canonical base");
        let cwd = base.join("work");
        let other = base.join("other");
        std::fs::create_dir(&cwd).expect("cwd");
        std::fs::create_dir(&other).expect("other");
        std::fs::write(cwd.join("in.txt"), "in").expect("in");
        std::fs::write(other.join("out.txt"), "out").expect("out");
        Tree {
            _dir: dir,
            cwd,
            other,
        }
    }

    fn root(path: &Path, access: RootAccess) -> WorkspaceRoot {
        WorkspaceRoot {
            path: path.to_string_lossy().to_string(),
            access,
        }
    }

    /// The plan directory is made on the first write of the plan, so scope
    /// has to accept it before it exists, and only for the plan file.
    #[test]
    fn the_plan_directory_is_in_scope_before_it_exists_and_made_for_the_plan_only() {
        let t = tree();
        let dir = t.other.join("plans").join("s1");
        let plan = crate::plan::PlanFile::new(dir.join("plan.md"));
        let roots = ScopeRoots::new(&t.cwd, &[], None).with_plan_file(&plan);
        assert!(!dir.exists());
        assert!(roots.allows(&dir.join("plan.md"), PathAccess::Write));
        assert!(roots.allows(&dir.join("plan.md"), PathAccess::Read));
        assert!(!roots.allows(
            &t.other.join("plans").join("s2").join("x"),
            PathAccess::Write
        ));

        roots
            .make_plan_dir_for(dir.join("other.md").to_str().unwrap(), &t.cwd)
            .unwrap();
        roots.make_plan_dir_for("notes.md", &t.cwd).unwrap();
        assert!(!dir.exists(), "only the plan file makes its directory");

        roots
            .make_plan_dir_for(dir.join("plan.md").to_str().unwrap(), &t.cwd)
            .unwrap();
        assert!(dir.is_dir());
    }

    #[test]
    fn relative_and_absolute_paths_inside_cwd_resolve() {
        let t = tree();
        let rel = resolve_existing("in.txt", &t.cwd, &[]).expect("relative");
        let abs = resolve_existing(t.cwd.join("in.txt").to_str().unwrap(), &t.cwd, &[])
            .expect("absolute");
        assert_eq!(rel, t.cwd.join("in.txt"));
        assert_eq!(rel, abs);
    }

    /// A path this process holds a record lock on cannot be opened by the
    /// file tools: closing the descriptor the tools take would let the
    /// session's lock go. Released, the path resolves again.
    #[test]
    fn a_path_this_process_locks_is_refused_until_it_is_released() {
        struct Release(PathBuf);
        impl Drop for Release {
            fn drop(&mut self) {
                crate::locked_paths::release(&self.0);
            }
        }
        let t = tree();
        let held = t.cwd.join("in.txt");
        assert!(crate::locked_paths::hold(&held));
        // The registry is one set for the whole process, so the entry leaves
        // even when an assertion below fails and another test holds the path.
        let _release = Release(held.clone());
        let err = resolve_existing("in.txt", &t.cwd, &[]).expect_err("held");
        assert!(
            err.to_string().contains("lock file this process holds"),
            "{err}"
        );
        let err = resolve_parent("in.txt", &t.cwd, &[]).expect_err("held");
        assert!(
            err.to_string().contains("lock file this process holds"),
            "{err}"
        );
        drop(_release);
        resolve_existing("in.txt", &t.cwd, &[]).expect("released resolves again");
        resolve_parent("in.txt", &t.cwd, &[]).expect("released parent resolves again");
    }

    #[test]
    fn dot_dot_cannot_leave_the_workspace() {
        let t = tree();
        let err = resolve_existing("../other/out.txt", &t.cwd, &[]).expect_err("escape");
        let text = err.to_string();
        assert!(text.contains("outside the workspace"), "{text}");
        assert!(text.contains("/add-dir"), "{text}");
        assert!(text.contains(t.other.to_str().unwrap()), "{text}");
    }

    #[test]
    fn a_root_admits_its_files_and_nothing_next_to_it() {
        let t = tree();
        let sibling = t.cwd.parent().unwrap().join("third");
        std::fs::create_dir(&sibling).unwrap();
        std::fs::write(sibling.join("x.txt"), "x").unwrap();
        let roots = vec![t.other.clone()];
        resolve_existing(t.other.join("out.txt").to_str().unwrap(), &t.cwd, &roots)
            .expect("inside the root");
        resolve_existing(sibling.join("x.txt").to_str().unwrap(), &t.cwd, &roots)
            .expect_err("a sibling of the root stays out");
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_inside_cwd_cannot_reach_outside_it() {
        let t = tree();
        std::os::unix::fs::symlink(t.other.join("out.txt"), t.cwd.join("link.txt")).unwrap();
        resolve_existing("link.txt", &t.cwd, &[]).expect_err("symlink escape");
        // With the target's directory as a root the same link resolves.
        resolve_existing("link.txt", &t.cwd, std::slice::from_ref(&t.other)).expect("allowed");
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_directory_inside_a_root_cannot_reach_outside_it() {
        let t = tree();
        let secret = t.cwd.parent().unwrap().join("secret");
        std::fs::create_dir(&secret).unwrap();
        std::fs::write(secret.join("key"), "k").unwrap();
        std::os::unix::fs::symlink(&secret, t.other.join("hop")).unwrap();
        resolve_existing(
            t.other.join("hop/key").to_str().unwrap(),
            &t.cwd,
            std::slice::from_ref(&t.other),
        )
        .expect_err("the link leads out of the root");
    }

    #[test]
    fn resolve_parent_accepts_a_new_file_in_a_write_root() {
        let t = tree();
        let target = t.other.join("new.txt");
        let resolved = resolve_parent(
            target.to_str().unwrap(),
            &t.cwd,
            std::slice::from_ref(&t.other),
        )
        .expect("new file in a root");
        assert_eq!(resolved, target);
        resolve_parent(target.to_str().unwrap(), &t.cwd, &[]).expect_err("no root, no write");
    }

    #[test]
    fn merge_root_adds_widens_and_skips_covered_directories() {
        let t = tree();
        let mut roots = Vec::new();
        assert_eq!(
            merge_root(
                &mut roots,
                &t.cwd,
                &t.cwd.join("sub"),
                RootAccess::ReadWrite
            ),
            RootChange::Covered,
            "inside the working directory"
        );
        assert_eq!(
            merge_root(&mut roots, &t.cwd, &t.other, RootAccess::Read),
            RootChange::Added
        );
        assert_eq!(
            merge_root(&mut roots, &t.cwd, &t.other, RootAccess::Read),
            RootChange::Covered
        );
        assert_eq!(
            merge_root(&mut roots, &t.cwd, &t.other, RootAccess::ReadWrite),
            RootChange::Widened
        );
        assert_eq!(roots.len(), 1);
        assert_eq!(roots[0].access, RootAccess::ReadWrite);
        // A read-write root covers a read of anything beneath it.
        assert_eq!(
            merge_root(&mut roots, &t.cwd, &t.other.join("deep"), RootAccess::Read),
            RootChange::Covered
        );
    }

    #[test]
    fn home_expansion_covers_tilde_and_tilde_slash_only() {
        let home = std::ffi::OsStr::new("/home/u");
        assert_eq!(expand_home_in("~", Some(home)), PathBuf::from("/home/u"));
        assert_eq!(
            expand_home_in("~/a/b", Some(home)),
            PathBuf::from("/home/u/a/b")
        );
        assert_eq!(
            expand_home_in("~other/a", Some(home)),
            PathBuf::from("~other/a")
        );
        // With no home the input stays as written, empty counting as none.
        assert_eq!(expand_home_in("~/a", None), PathBuf::from("~/a"));
        assert_eq!(
            expand_home_in("~", Some(std::ffi::OsStr::new(""))),
            PathBuf::from("~")
        );
    }

    #[test]
    fn lenient_canonicalization_keeps_a_missing_path_where_it_is() {
        let t = tree();
        let missing = t.cwd.join("a/b/c.txt");
        assert_eq!(canonicalize_lenient(&missing), Some(missing.clone()));
        // `..` over a missing directory is applied lexically.
        let tricky = t.cwd.join("nope/../../other/new.txt");
        assert_eq!(canonicalize_lenient(&tricky), Some(t.other.join("new.txt")));
    }

    #[cfg(unix)]
    #[test]
    fn lenient_canonicalization_refuses_a_dangling_link() {
        let t = tree();
        std::os::unix::fs::symlink(t.other.join("missing"), t.cwd.join("dangling")).unwrap();
        assert_eq!(canonicalize_lenient(&t.cwd.join("dangling")), None);
    }

    #[cfg(unix)]
    #[test]
    fn a_dangling_link_inside_a_root_raises_no_need() {
        let t = tree();
        std::os::unix::fs::symlink("/nonexistent/x", t.cwd.join("dangling")).unwrap();
        let roots = ScopeRoots::new(&t.cwd, &[], None);
        let write = WriteFileTool::new();
        let needs = scope_needs(
            write.descriptor(),
            &json!({"path": "dangling", "content": "x"}),
            &t.cwd,
            &roots,
        );
        assert!(needs.is_empty(), "{needs:?}");
        let needs = scope_needs(
            read_tool().descriptor(),
            &json!({"path": "dangling"}),
            &t.cwd,
            &roots,
        );
        assert!(needs.is_empty(), "{needs:?}");
    }

    #[cfg(unix)]
    #[test]
    fn a_dangling_link_outside_every_root_names_its_directory() {
        let t = tree();
        std::os::unix::fs::symlink("/nonexistent/x", t.other.join("dangling")).unwrap();
        let roots = ScopeRoots::new(&t.cwd, &[], None);
        let needs = scope_needs(
            read_tool().descriptor(),
            &json!({"path": t.other.join("dangling").to_str().unwrap()}),
            &t.cwd,
            &roots,
        );
        assert_eq!(needs.len(), 1);
        assert_eq!(needs[0].dir, t.other);
    }

    #[test]
    fn scope_roots_keep_read_and_write_apart() {
        let t = tree();
        let read_only = t.cwd.parent().unwrap().join("ro");
        std::fs::create_dir(&read_only).unwrap();
        let scope = ScopeRoots::new(
            &t.cwd,
            &[
                root(&t.other, RootAccess::ReadWrite),
                root(&read_only, RootAccess::Read),
            ],
            None,
        );
        assert!(scope.allows(&t.cwd.join("in.txt"), PathAccess::Write));
        assert!(scope.allows(&t.other.join("out.txt"), PathAccess::Write));
        assert!(scope.allows(&read_only, PathAccess::Read));
        assert!(!scope.allows(&read_only, PathAccess::Write));
    }

    #[test]
    fn needs_list_the_directory_and_access_of_each_outside_path() {
        let t = tree();
        let read = read_tool();
        let write = WriteFileTool::default();
        let scope = ScopeRoots::new(&t.cwd, &[], None);

        let inside = scope_needs(
            read.descriptor(),
            &json!({"path": "in.txt"}),
            &t.cwd,
            &scope,
        );
        assert!(inside.is_empty());

        let outside = scope_needs(
            read.descriptor(),
            &json!({"path": t.other.join("out.txt").to_str().unwrap()}),
            &t.cwd,
            &scope,
        );
        assert_eq!(outside.len(), 1);
        assert_eq!(outside[0].dir, t.other);
        assert_eq!(outside[0].access, PathAccess::Read);

        // A file that does not exist yet is judged by where it would be.
        let new_file = scope_needs(
            write.descriptor(),
            &json!({"path": "../other/new.txt", "content": ""}),
            &t.cwd,
            &scope,
        );
        assert_eq!(new_file.len(), 1);
        assert_eq!(new_file[0].dir, t.other);
        assert_eq!(new_file[0].access, PathAccess::Write);
    }

    #[test]
    fn a_read_only_root_still_needs_approval_for_a_write() {
        let t = tree();
        let write = WriteFileTool::default();
        let args = json!({"path": t.other.join("out.txt").to_str().unwrap(), "content": ""});
        let read_root = ScopeRoots::new(&t.cwd, &[root(&t.other, RootAccess::Read)], None);
        assert_eq!(
            scope_needs(write.descriptor(), &args, &t.cwd, &read_root).len(),
            1
        );
        let rw_root = ScopeRoots::new(&t.cwd, &[root(&t.other, RootAccess::ReadWrite)], None);
        assert!(scope_needs(write.descriptor(), &args, &t.cwd, &rw_root).is_empty());
    }

    #[test]
    fn two_paths_in_one_directory_make_one_need() {
        let t = tree();
        std::fs::write(t.other.join("b.txt"), "b").unwrap();
        let read = read_tool();
        let scope = ScopeRoots::new(&t.cwd, &[], None);
        let a = scope_needs(
            read.descriptor(),
            &json!({"path": t.other.join("out.txt").to_str().unwrap()}),
            &t.cwd,
            &scope,
        );
        let b = scope_needs(
            read.descriptor(),
            &json!({"path": t.other.join("b.txt").to_str().unwrap()}),
            &t.cwd,
            &scope,
        );
        assert_eq!(a[0].dir, b[0].dir);
    }

    // The file tools, each handed a root through `ToolContext`.

    fn ctx(cwd: &Path, read: &[PathBuf], write: &[PathBuf]) -> ToolContext {
        ToolContext {
            roots: ScopeRoots::new(cwd, &[], None).with_extra(read, write),
            ..ToolContext::new(cwd)
        }
    }

    #[tokio::test]
    async fn write_file_writes_in_a_write_root_and_refuses_a_read_only_one() {
        let t = tree();
        let tool = WriteFileTool::default();
        let target = t.other.join("made.txt");
        let args = json!({ "path": target.to_str().unwrap(), "content": "hi" });
        let roots = [t.other.clone()];

        // A read root alone does not allow a write.
        let err = tool
            .run(args.clone(), &ctx(&t.cwd, &roots, &[]))
            .await
            .into_result()
            .expect_err("read-only root");
        let text = err.to_string();
        assert!(text.contains("outside the workspace"), "{text}");
        assert!(!target.exists());

        tool.run(args, &ctx(&t.cwd, &roots, &roots))
            .await
            .into_result()
            .expect("write root");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "hi");
    }

    #[tokio::test]
    async fn edit_file_edits_in_a_write_root_after_reading_it() {
        let t = tree();
        let read = ReadFileTool::new();
        let edit = crate::edit_file::EditFileTool::new();
        let target = t.other.join("out.txt");
        let roots = [t.other.clone()];
        let context = ctx(&t.cwd, &roots, &roots);
        let edit_args = json!({
            "path": target.to_str().unwrap(),
            "old_string": "out",
            "new_string": "changed",
        });

        read.run(json!({ "path": target.to_str().unwrap() }), &context)
            .await
            .into_result()
            .expect("read");
        // The preview resolves against the same roots, so the diff shows.
        assert!(edit.preview_with_context(&edit_args, &context).is_some());
        // Same session, so the read counts, but no write root.
        let read_only = ToolContext {
            state: context.state.clone(),
            ..ctx(&t.cwd, &roots, &[])
        };
        assert!(
            edit.preview_with_context(&edit_args, &read_only).is_none(),
            "no preview for a file the call may not write"
        );
        edit.run(edit_args, &context)
            .await
            .into_result()
            .expect("edit");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "changed");
    }

    #[tokio::test]
    async fn grep_and_glob_search_an_extra_root_and_show_absolute_paths() {
        let t = tree();
        let roots = [t.other.clone()];
        let context = ctx(&t.cwd, &roots, &[]);
        let dir = t.other.to_str().unwrap();

        let found = crate::grep::GrepTool::new()
            .run(json!({ "pattern": "out", "path": dir }), &context)
            .await
            .into_result()
            .expect("grep");
        assert!(
            found.contains(t.other.join("out.txt").to_str().unwrap()),
            "{found}"
        );

        let found = crate::glob::GlobTool::new()
            .run(json!({ "pattern": "*.txt", "path": dir }), &context)
            .await
            .into_result()
            .expect("glob");
        assert!(
            found.contains(t.other.join("out.txt").to_str().unwrap()),
            "{found}"
        );

        let bare = ToolContext::new(&t.cwd);
        for tool in [
            crate::grep::GrepTool::new().run(json!({ "pattern": "out", "path": dir }), &bare),
            crate::glob::GlobTool::new().run(json!({ "pattern": "*.txt", "path": dir }), &bare),
        ] {
            let err = tool.await.into_result().expect_err("no roots, no access");
            assert!(err.to_string().contains("outside the workspace"), "{err}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_cwd_still_accepts_in_scope_paths() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let real = tmp.path().join("real");
        std::fs::create_dir(&real).unwrap();
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        std::fs::write(real.join("file.txt"), "x").unwrap();
        let resolved = resolve_existing("file.txt", &link, &[]).expect("in scope");
        assert_eq!(
            resolved,
            std::fs::canonicalize(real.join("file.txt")).unwrap()
        );
        let parent = resolve_parent("new.txt", &link, &[]).expect("new file");
        assert_eq!(
            parent,
            std::fs::canonicalize(&real).unwrap().join("new.txt")
        );
    }
}
