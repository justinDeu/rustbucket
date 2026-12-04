//! Shared plumbing for the `grep` and `glob` tools: path resolution, the
//! directory walker, and how result paths are shown.

use crate::permissions::ReadDeny;
use crate::scope::resolve_existing;
use anyhow::{Result, anyhow};
use ignore::overrides::{Override, OverrideBuilder};
use ignore::{DirEntry, WalkBuilder};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Where a search starts, and the directory result paths are shown against.
pub(crate) struct SearchRoot {
    /// Canonical search start: a directory, or a single file.
    pub root: PathBuf,
    /// Canonical working directory. Results are shown relative to it so the
    /// model can pass them straight to `read_file`.
    pub cwd: PathBuf,
    /// The read deny list, when the call's state holds one: the walk skips
    /// the paths it covers.
    deny: Option<Arc<ReadDeny>>,
    /// Paths the walk skipped because of it.
    skipped: Arc<AtomicUsize>,
}

impl SearchRoot {
    /// Resolve the optional `path` argument with the same confinement rule
    /// the other file tools use: the working directory or one of the extra
    /// read `roots`. No path means the working directory.
    pub fn resolve(
        path: Option<&str>,
        cwd: &Path,
        roots: &[PathBuf],
        deny: Option<Arc<ReadDeny>>,
    ) -> Result<Self> {
        let raw = match path.map(str::trim) {
            None | Some("") => ".",
            Some(raw) => raw,
        };
        let root = resolve_existing(raw, cwd, roots)?;
        let cwd = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
        Ok(Self {
            root,
            cwd,
            deny,
            skipped: Arc::default(),
        })
    }

    /// `path` as shown to the model: relative to the working directory, with
    /// forward slashes.
    pub fn display(&self, path: &Path) -> String {
        let shown = path.strip_prefix(&self.cwd).unwrap_or(path);
        if shown.as_os_str().is_empty() {
            return ".".to_string();
        }
        shown.to_string_lossy().replace('\\', "/")
    }

    /// A walker over the search root that behaves like `rg` with one
    /// difference: hidden files are searched (`.github/`, `.env.example`),
    /// except for `.git` itself. `.gitignore`, `.ignore` and the git exclude
    /// files apply even when the directory is not a git repository, and
    /// entries come in path order so results are stable from run to run.
    /// Entries the read deny list covers are left out, a directory with
    /// everything in it, and counted for [`Self::skipped_note`]. The root
    /// itself is the caller's to judge: the gate did.
    pub fn walker(&self) -> WalkBuilder {
        let mut builder = WalkBuilder::new(&self.root);
        let deny = self.deny.clone();
        let skipped = self.skipped.clone();
        builder
            .hidden(false)
            .require_git(false)
            .sort_by_file_name(|a, b| a.cmp(b))
            .filter_entry(move |entry| {
                if entry.depth() == 0 {
                    return true;
                }
                if entry.file_name() == ".git" {
                    return false;
                }
                if deny
                    .as_ref()
                    .is_some_and(|deny| deny.is_denied(entry.path()))
                {
                    skipped.fetch_add(1, Ordering::Relaxed);
                    return false;
                }
                // A file this process holds a record lock on. Opening it
                // to search it would let the lock go.
                if crate::locked_paths::is_held(entry.path()) {
                    return false;
                }
                true
            });
        builder
    }

    /// The line that tells the model the walk left paths out.
    pub fn skipped_note(&self) -> Option<String> {
        skipped_note(self.skipped.load(Ordering::Relaxed))
    }

    /// Compile a gitignore-style glob relative to the search root. A
    /// pattern without a slash matches at any depth, `**` crosses
    /// directories, and a leading `!` excludes.
    pub fn glob(&self, pattern: &str) -> Result<GlobFilter> {
        // A single file as the root has no directory to be relative to.
        let base = if self.root.is_dir() {
            self.root.clone()
        } else {
            self.root.parent().unwrap_or(&self.cwd).to_path_buf()
        };
        let mut builder = OverrideBuilder::new(base);
        builder
            .add(pattern)
            .map_err(|e| anyhow!("invalid glob {pattern:?}: {e}"))?;
        let overrides = builder
            .build()
            .map_err(|e| anyhow!("invalid glob {pattern:?}: {e}"))?;
        Ok(GlobFilter(overrides))
    }
}

/// A glob that narrows which files a walk reports.
///
/// The walker's own `overrides` are not used for this: an override match
/// beats `.gitignore`, so `*.rs` would bring ignored build output back in.
/// Applied to the walk's results instead, the glob only ever removes files.
pub(crate) struct GlobFilter(Override);

impl GlobFilter {
    /// Whether the walk should report this file. A search root given as a
    /// file is always kept: the caller named it.
    pub fn keeps(&self, entry: &DirEntry) -> bool {
        entry.depth() == 0 || !self.0.matched(entry.path(), false).is_ignore()
    }
}

/// The text appended to a result when `count` paths were left out.
pub(crate) fn skipped_note(count: usize) -> Option<String> {
    (count > 0).then(|| {
        format!(
            "[{count} path{} skipped by read_deny. Ask the user to read {} directly if it is needed.]",
            if count == 1 { "" } else { "s" },
            if count == 1 { "it" } else { "them" },
        )
    })
}

/// Read an optional string argument, treating blank as absent.
pub(crate) fn opt_str<'a>(args: &'a serde_json::Value, key: &str) -> Option<&'a str> {
    args.get(key)
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// Read an optional boolean argument.
pub(crate) fn opt_bool(args: &serde_json::Value, key: &str) -> bool {
    args.get(key).and_then(|v| v.as_bool()).unwrap_or(false)
}

/// Read an optional non-negative integer argument.
pub(crate) fn opt_usize(args: &serde_json::Value, key: &str) -> Result<Option<usize>> {
    match args.get(key) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(value) => value
            .as_u64()
            .map(|n| Some(n as usize))
            .ok_or_else(|| anyhow!("{key} must be a non-negative integer")),
    }
}
