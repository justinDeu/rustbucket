//! File snapshots for rewind: one shadow git repository per workspace, in
//! the data directory, owned by rustbucket.
//!
//! A snapshot is the workspace's tree as git sees it, ignoring what the
//! workspace's own `.gitignore` files exclude plus a built-in list: `git
//! add -A` into the shadow index, then `write-tree`. The trees are kept
//! alive by a chain of commits under one ref per session,
//! `refs/rb/<session id>`, whose subjects say which turn a tree was taken
//! before. No branch is ever checked out, the user's own `.git` is never
//! touched, and every git call names both directories explicitly, so the
//! shadow repo and the workspace it watches stay strangers.
//!
//! A restore is careful with what it did not snapshot. A path any ignore
//! rule matches now — the workspace's own files, the repository around the
//! workspace, or the configured excludes — is never written over and never
//! removed, and a path that was excluded when the target tree was taken
//! (the exclude list of the moment is stored beside every tree) is left
//! alone as well, for the rules change between a snapshot and a rewind.
//! A directory is only ever replaced when every file under it is one the
//! pre-restore snapshot holds.
//!
//! git never writes the workspace itself. It stages the files a restore
//! writes, filters and eol rules applied, in a directory of the shadow;
//! the restore copies each into a new file beside its destination and
//! renames it over the destination in one step. Every write and removal
//! reaches its file through directories opened one at a time, none through
//! a symlink, so a parent swapped for a link at any moment is refused, not
//! followed. Removals run before writes (a write can turn a directory into
//! a link a later removal would follow). An apply's restore notes each
//! path's state before its last check against the side its merge judged,
//! and every write and removal compares that state again right before its
//! rename or unlink, leaving a changed path alone. Two windows remain: the
//! instant between that last look and the rename, and a program holding
//! the old file open, whose writes after the rename land in the replaced
//! file that no snapshot has. The timestamps the look compares are as fine
//! as the file system keeps them.
//!
//! The state before a restore is snapshotted first, as the chain's
//! `current` commit, and [`Snapshots::redo`] puts the files back to it, so
//! a restore is undone by `/redo` even after the turns around it are cut.
//! A redo that would step over later work refuses: each redo entry carries
//! the shadow repo's count of turn snapshot attempts, and any attempt
//! after the entry was pushed — any session's, taken, failed or refused —
//! makes the state the entry holds older than the workspace.

mod at;

use crate::exec::{Capture, EnvPolicy, Exec, ExecOutcome, ExecPurpose, ProcessSpec, StdinSpec};
use crate::file_support::digest;
use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;
use tokio::sync::Mutex as AsyncMutex;

/// How long one git call may take. `git add -A` over a workspace at the
/// limit takes seconds; everything else is fast.
const GIT_TIMEOUT: Duration = Duration::from_secs(60);
/// How long a background `git gc` may take.
const GC_TIMEOUT: Duration = Duration::from_secs(600);
/// How often a shadow repo is collected: `git gc --prune=30.days` at most
/// once a day per repo, off the turn's path.
const GC_EVERY_SECS: u64 = 24 * 60 * 60;
/// A shadow repo is not collected before it holds this many snapshots, so
/// a session that runs two turns never pays for a gc it started.
const GC_AFTER_SNAPSHOTS: u64 = 10;
/// ...and not within this much time of its birth, so the gc of a repo that
/// is still being filled in cannot slow a turn.
const GC_AFTER_SECS: u64 = 60 * 60;
/// The size limits are judged again every this many snapshots, so a
/// workspace that grew past them is refused rather than snapshotted
/// forever, and one judged under limits that changed is judged anew.
const REJUDGE_EVERY: u64 = 20;
/// The most output one git call may keep. The walk of a long chain and a
/// wide diff are the biggest.
const GIT_OUTPUT_CAP: usize = 16 * 1024 * 1024;

/// What git is told to leave out besides the workspace's own ignore files.
/// Written into the shadow repo's `info/exclude`, which the workspace
/// cannot reach. `env/` and `out/` are not on the list: a Terraform layout
/// keeps real files in `env/<stage>/`, and some projects keep source in
/// `out/`. A workspace that ignores them says so in its own `.gitignore`.
/// A restore's temp names (`.rb-restore-<pid>-<n>`, [`at::temp_pid`]) are
/// on it: one a crash left behind is never content, not for a snapshot and
/// not for an isolated child's diff, whose copy stages under the same
/// exclude.
const BUILTIN_EXCLUDES: &[&str] = &[
    ".git/",
    "node_modules/",
    "target/",
    ".venv/",
    "venv/",
    "__pycache__/",
    "dist/",
    "build/",
    ".cache/",
    ".rb-restore-[0-9]*-[0-9]*",
];

/// The subjects of chain commits that are not keyed by a turn: taken when
/// a turn ends (`end`), before a restore (`current`) and after one
/// (`restored`). A turn key is the id of the user message its turn answers,
/// so a rewind to that turn finds the tree. What [`Snapshots::redo`]
/// restores to is the session's redo stack (`redo.<session>` markers,
/// pushed beside every `current`); the chain keeps the history either way.
const SUBJECT_END: &str = "end";
const SUBJECT_CURRENT: &str = "current";
const SUBJECT_RESTORED: &str = "restored";

/// What a redo says when turns ran in the workspace after the restore it
/// would step over: another session's turns, or this session's own on a
/// snapshot that failed or was refused. Nothing is put back.
pub const REDO_STALE: &str = "Files changed since that restore (another session or a \
     later turn); nothing redone.";

/// The chain subjects that carry no turn key.
const SPECIAL_SUBJECTS: &[&str] = &[SUBJECT_END, SUBJECT_CURRENT, SUBJECT_RESTORED];

/// What one snapshot call needs to know. The host's defaults, patched per
/// session by `rb.opt.snapshots`.
#[derive(Clone, Debug)]
pub struct SnapshotOptions {
    /// Patterns to exclude besides the built-in list, in `.gitignore`
    /// syntax.
    pub exclude: Vec<String>,
    /// The first snapshot of a workspace is refused above this many files.
    pub max_files: u64,
    /// The first snapshot of a workspace is refused above this many bytes
    /// of file content.
    pub max_bytes: u64,
}

impl Default for SnapshotOptions {
    fn default() -> Self {
        Self {
            exclude: Vec::new(),
            max_files: 20_000,
            max_bytes: 500 * 1024 * 1024,
        }
    }
}

impl SnapshotOptions {
    /// The patterns in effect: the built-in list plus the configured ones.
    fn excludes(&self) -> Vec<String> {
        BUILTIN_EXCLUDES
            .iter()
            .map(|pattern| pattern.to_string())
            .chain(self.exclude.iter().cloned())
            .collect()
    }

    /// What a refusal or a judgment is keyed by, so limits that changed
    /// make the workspace judged again instead of staying refused.
    fn limits_key(&self) -> String {
        format!("max_files={};max_bytes={}", self.max_files, self.max_bytes)
    }
}

/// How one snapshot call ended.
#[derive(Debug, PartialEq, Eq)]
pub enum SnapshotStatus {
    /// The tree is in the chain. `first` when this call also judged the
    /// workspace against the size limits.
    Taken { first: bool },
    /// The workspace is refused: its root, or its size. Every later call
    /// with the same limits skips it; only the transcript rewinds.
    Refused { reason: String },
    /// A git call failed. The turn goes on, and the next turn tries again.
    Failed { reason: String },
}

/// What [`Snapshots::snapshot_tree`] took: the tree, and whether this call
/// also judged the workspace against the size limits.
struct TreeTaken {
    first: bool,
    tree: String,
}

/// Why [`Snapshots::snapshot_tree`] ended without a tree.
enum TakeFailed {
    Refused(String),
    Failed(String),
}

/// One file of an isolated child's changes, as the spawn's `changes`
/// payload lists it. `added` and `removed` are the line counts, `None`
/// where the file is binary.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct FileChange {
    pub path: String,
    /// `added`, `modified` or `removed`.
    pub status: &'static str,
    pub added: Option<u64>,
    pub removed: Option<u64>,
    /// The file's mode changed and nothing else did (a `chmod`): the line
    /// counts say zero because no byte moved.
    pub mode_changed: bool,
}

/// A path the isolated child's workspace does not cover, as the spawn's
/// `changes` payload lists it under `skipped`: a nested git repository of
/// the workspace (its directory is empty in the copy and edits inside it
/// are not collected), a build directory too large to copy, or tracked
/// files under an excluded name that could not be brought along.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SkippedPath {
    pub path: String,
    pub reason: String,
}

impl SkippedPath {
    pub fn new(path: impl Into<String>, reason: &str) -> Self {
        Self {
            path: path.into(),
            reason: reason.to_string(),
        }
    }
}

/// The reason a nested git repository of the workspace is skipped.
pub const SKIPPED_NESTED_REPO: &str = "nested repository, not copied";
/// The reason tracked files under an excluded name were left out of the
/// copy: together they were over the snapshot limits.
pub const SKIPPED_OVER_SNAPSHOT_LIMITS: &str =
    "tracked files under an excluded name were over the snapshot limits";
/// The reason a build directory over the file cap is skipped.
pub const SKIPPED_OVER_FILE_CAP: &str = "not copied: over the file cap";
/// The reason an apply's restore refuses a path: the workspace changed it
/// under the apply, after the side the merge judged was taken. The path is
/// written by no one and named.
const CHANGED_DURING_APPLY: &str = "changed in the workspace during the apply";
/// Why a restore leaves a path whose parent is no plain directory alone.
const PARENT_NOT_PLAIN: &str = "a parent directory is a symlink or a file";

/// What [`Snapshots::agent_base`] pinned for a child: the commit its copy
/// checks out at, and the excluded names whose tracked files were left out
/// of it because together they were over the snapshot limits. The commit is
/// always a whole base; `skipped` names what it does not carry.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AgentBase {
    pub commit: String,
    pub skipped: Vec<SkippedPath>,
}

/// What one isolated run did to its workspace: the files that changed,
/// the paths the copy never covered, and each changed path's blob in the
/// copy's staged tree. A deletion has no entry, which is how a caller
/// tells "the copy still holds what was applied" (the recorded blob) from
/// "the copy moved since" (a different blob, or none).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WorktreeDiff {
    pub files: Vec<FileChange>,
    pub skipped: Vec<SkippedPath>,
    /// Changed path → blob oid of the copy's staged tree.
    pub blobs: HashMap<String, String>,
}

/// The child side of a [`Snapshots::worktree_apply`]: the shadow repo the
/// copy's base is pinned in, the copy's directory and the base commit —
/// the three things the engine's worktree marker holds.
#[derive(Debug, Clone)]
pub struct WorktreeChild {
    pub shadow: PathBuf,
    pub dir: PathBuf,
    pub base: String,
}

/// What one applied path now holds and what it held: the merged blob the
/// apply wrote (`written`, nothing for a deletion) and the blob the
/// workspace held at the path before (`from`, nothing when the path was
/// not there). The marker keeps both beside the copy's blob so a later
/// apply can tell a write that stands from one a rewind took away.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ApplyBlobs {
    pub written: Option<String>,
    pub from: Option<String>,
}

/// How [`Snapshots::worktree_apply`] ended.
#[derive(Debug)]
pub enum ApplyOutcome {
    /// The merged paths went through the restore: the files written back —
    /// with the asked paths the workspace already held the merge's answer
    /// for, applied with no write of their own — the files removed, the
    /// paths left alone with why, and the asked paths written nowhere
    /// because the workspace changed under them while this apply ran.
    /// `blobs` names, for each of those paths, the content the apply left
    /// there and the content it replaced, so a later apply can tell a
    /// write that still stands from one a rewind or an edit took away.
    Applied {
        restored: Vec<String>,
        removed: Vec<String>,
        skipped: Vec<(String, String)>,
        during: Vec<String>,
        blobs: HashMap<String, ApplyBlobs>,
    },
    /// Nothing was applied: the three-way merge did not settle these of
    /// the asked paths, so the parent can ask again without them.
    Conflicted { conflicts: Vec<String> },
    /// Nothing was applied, and why.
    Unavailable(String),
}

/// Why an isolated child's workspace could not be made.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WorktreeError {
    /// The workspace is refused by the snapshot limits or its bounds, with
    /// the reason the user should see.
    Refused(String),
    /// A git call failed, or the worktree could not be built.
    Failed(String),
}

impl WorktreeError {
    /// The reason as one line, for the spawn's refusal.
    pub fn reason(&self) -> &str {
        match self {
            Self::Refused(reason) | Self::Failed(reason) => reason,
        }
    }
}

/// One call of [`Snapshots::restore_chain`]: everything the shared body of
/// a restore needs — the session, the workspace and its shadow repo, the
/// options, the tree to restore to, whether the state right before the
/// restore is pushed onto the session's redo stack, the only paths
/// the restore may touch (`None`: every differing one), and, for an
/// apply's restore, the side the merge judged the workspace by.
struct RestoreCall<'a> {
    session_id: &'a str,
    workspace: &'a Path,
    shadow: &'a Path,
    options: &'a SnapshotOptions,
    target: &'a str,
    push_current: bool,
    only: Option<&'a HashSet<Vec<u8>>>,
    /// An apply passes the tree its merge read the workspace as, and the
    /// paths of its write set that tree does not hold: a path whose live
    /// state no longer matches that side was changed under the apply —
    /// after the snapshot the merge worked from — and is not the apply's
    /// to write or remove. The comparison runs inside the restore, right
    /// before the writes, the last moment the state is only being read.
    /// Every other restore judges nothing and passes `None`.
    judged: Option<(&'a str, &'a HashSet<Vec<u8>>)>,
}

/// What a restore did to the workspace, with paths relative to its root.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RestoreReport {
    /// Files written back from the snapshot tree.
    pub restored: Vec<String>,
    /// Files removed because the snapshot tree does not have them.
    pub removed: Vec<String>,
    /// Files left alone, with why in one short line.
    pub skipped: Vec<(String, String)>,
}

/// How a restore ended.
#[derive(Debug)]
pub enum RestoreOutcome {
    /// The files were put back, or nothing needed to be. What the report
    /// says is what the workspace really holds now, also when a git call
    /// failed halfway.
    Restored(RestoreReport),
    /// Nothing was restored, and why: the workspace has no snapshots, or
    /// none for that turn. The transcript cut can still happen.
    Unavailable(String),
}

/// One entry of a session's redo stack: the tree of the state right before
/// a restore, and the shadow repo's turn count when the entry was pushed.
/// A redo whose repo has counted a later attempt steps over work it cannot
/// see, so it refuses instead.
#[derive(Clone, Debug)]
struct RedoEntry {
    tree: String,
    turns: u64,
}

/// One commit of a session's snapshot chain, newest first: the subject a
/// rewind matches a turn by, and how many files differ between that tree
/// and the chain's newest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChainEntry {
    pub subject: String,
    pub files_changed: u32,
}

/// What a session's snapshot chain looks like, for the turns a picker
/// shows. A workspace the store refuses can still have a chain — the turns
/// before the refusal stay restorable — so a refusal is never this; ask
/// [`Snapshots::refusal_of`] beside it.
#[derive(Debug)]
pub enum ChainState {
    /// The keyed commits of the chain, newest first.
    Chain(Vec<ChainEntry>),
    /// The session has no chain: nothing was ever snapshotted for it.
    Empty,
}

/// The oldest git the isolated-child worktrees run on. An apply merges
/// the copy's tree into the parent's with `git merge-tree --write-tree
/// --name-only -z -X no-renames --merge-base <base>`, taking exit 1 as
/// "conflicted". `--write-tree` with `-z`, `--name-only` and that exit
/// contract came with 2.38's real-merge rewrite, `--merge-base` with
/// 2.40 (merged after 2.39.0 was cut), and `-X <strategy-option>` with
/// 2.43 — v2.42.0's `builtin/merge-tree.c` has no strategy option,
/// v2.43.0's takes it, and only 2.46 documented it. The constant names
/// the oldest of them, so a git below it is refused at spawn instead of
/// failing every apply with a usage error.
const MIN_GIT_FOR_WORKTREES: (u32, u32) = (2, 43);

/// The version `git --version` prints, as `(major, minor)`. The text is
/// `git version 2.47.1`; an Apple git appends its own tag after the
/// numbers, which the parse stops before.
fn parse_git_version(text: &str) -> Option<(u32, u32)> {
    let mut numbers = text
        .split_whitespace()
        .nth(2)
        .map(|version| version.split('.'))
        .into_iter()
        .flatten();
    let major = numbers.next().and_then(|n| n.parse::<u32>().ok());
    let minor = numbers.next().and_then(|n| n.parse::<u32>().ok());
    major.zip(minor)
}

/// The snapshot store: the shadow repos under one directory, one per
/// workspace, and the git calls that work them.
pub struct Snapshots {
    exec: Exec,
    /// `<data dir>/snapshots`.
    root: PathBuf,
    /// The daemon's `$HOME`, resolved once at construction: a workspace
    /// that is the home directory, or holds it, is refused.
    home: Option<PathBuf>,
    /// One lock per shadow repo: git's index is one file, so two sessions
    /// in one workspace never work it at once.
    locks: StdMutex<HashMap<PathBuf, Arc<AsyncMutex<()>>>>,
    /// Sessions already told in a transcript why their workspace is not
    /// snapshotted. The notice goes out once per session per daemon run.
    told: StdMutex<Vec<String>>,
    /// The user's global config keys this store blanks in every call into
    /// a shadow repo (`git_guard::global_program_keys`).
    blanked: Vec<String>,
    /// The git this store runs, probed once: `None` until then, `Some(None)`
    /// when the probe failed.
    git_version: StdMutex<Option<Option<(u32, u32)>>>,
    /// Test-only: run right before a restore removes or writes a path,
    /// with the path, so a test can change the workspace at that moment.
    #[cfg(test)]
    #[allow(clippy::type_complexity)]
    before_change: StdMutex<Option<Box<dyn FnMut(&[u8]) + Send>>>,
    /// Test-only: the background collections started, so a test can wait
    /// for them ([`Snapshots::finish_collections`]) before its directory is
    /// removed. A test runtime dropped mid-run kills the `git gc` it
    /// started but not the `git repack` that `gc` started in turn, and that
    /// one recreates `objects/pack` in a shadow repo the test already removed.
    #[cfg(test)]
    collections: StdMutex<Vec<tokio::task::JoinHandle<()>>>,
}

impl Snapshots {
    pub fn new(exec: Exec, root: PathBuf, home: Option<PathBuf>) -> Self {
        sweep_stage_leftovers(&root);
        sweep_journaled_leftovers(&root);
        Self {
            exec,
            root,
            // A symlinked `$HOME` would compare unequal to a canonical
            // workspace path and slip the refusal.
            home: home.and_then(|home| std::fs::canonicalize(&home).ok().or(Some(home))),
            locks: StdMutex::new(HashMap::new()),
            told: StdMutex::new(Vec::new()),
            blanked: crate::git_guard::global_program_keys().to_vec(),
            git_version: StdMutex::new(None),
            #[cfg(test)]
            before_change: StdMutex::new(None),
            #[cfg(test)]
            collections: StdMutex::new(Vec::new()),
        }
    }

    /// Whether `session_id` was already told its workspace is not
    /// snapshotted, and marks it told when not.
    pub fn told_refusal(&self, session_id: &str) -> bool {
        let mut told = self.told.lock().unwrap_or_else(|e| e.into_inner());
        if told.iter().any(|id| id == session_id) {
            return true;
        }
        told.push(session_id.to_string());
        false
    }

    /// The shadow repo of `workspace`, by the hash of its canonical path.
    fn shadow_of(&self, workspace: &Path) -> PathBuf {
        self.root
            .join(hex(&digest(workspace.as_os_str().as_encoded_bytes())))
    }

    /// The refusal standing on `shadow`, with the limits it was refused
    /// under. A refusal under other limits is not standing: the next
    /// snapshot judges the workspace again.
    fn standing_refusal(shadow: &Path) -> Option<(String, String)> {
        let text = std::fs::read_to_string(marker_of(shadow, "refused")).ok()?;
        let mut lines = text.lines();
        let reason = lines.next()?.trim().to_string();
        if reason.is_empty() {
            return None;
        }
        Some((reason, lines.next().unwrap_or("").trim().to_string()))
    }

    fn stamp_refusal(&self, shadow: &Path, reason: &str, limits: &str) {
        let _ = std::fs::create_dir_all(&self.root);
        let _ = std::fs::write(
            marker_of(shadow, "refused"),
            format!("{reason}\n{limits}\n"),
        );
    }

    /// The refusal standing on `workspace`'s shadow under exactly these
    /// limits: new snapshots of it are refused, and the session's clients
    /// are told why. The chain that exists is not the refusal's business —
    /// a restore, a redo and the turn counts all use it whatever stands.
    pub fn refusal_of(&self, workspace: &Path, options: &SnapshotOptions) -> Option<String> {
        let canonical = std::fs::canonicalize(workspace).ok()?;
        let shadow = self.shadow_of(&canonical);
        match Self::standing_refusal(&shadow) {
            Some((reason, key)) if key == options.limits_key() => Some(reason),
            _ => None,
        }
    }

    /// Why `workspace` is out of bounds for snapshots: the filesystem root,
    /// or the home directory, or a directory that holds it.
    fn out_of_bounds(&self, workspace: &Path) -> Option<String> {
        if workspace == Path::new("/") {
            return Some("the workspace is the filesystem root".to_string());
        }
        let home = self.home.as_deref()?;
        if home == workspace {
            return Some(format!(
                "the workspace is the home directory ({})",
                workspace.display()
            ));
        }
        if home.starts_with(workspace) {
            return Some(format!(
                "the workspace holds the home directory ({})",
                workspace.display()
            ));
        }
        None
    }

    fn lock_for(&self, shadow: &Path) -> Arc<AsyncMutex<()>> {
        let mut locks = self.locks.lock().unwrap_or_else(|e| e.into_inner());
        locks
            .entry(shadow.to_path_buf())
            .or_insert_with(|| Arc::new(AsyncMutex::new(())))
            .clone()
    }

    /// A lock file git left behind in the shadow repo, most often by a
    /// call the timeout killed. The caller holds the repo's serial lock,
    /// so no live git of ours owns it, and the user's `.git` is another
    /// directory entirely.
    fn clear_index_lock(shadow: &Path) {
        let _ = std::fs::remove_file(shadow.join("index.lock"));
    }

    /// The session's redo stack, newest first: the state right before each
    /// restore it made that nothing has consumed yet — the tree, and the
    /// shadow repo's turn count as it stood when the entry was pushed.
    /// Kept beside the shadow repo, per session, as a marker file of
    /// `<tree> <turns>` lines.
    fn redo_stack(shadow: &Path, session_id: &str) -> Vec<RedoEntry> {
        std::fs::read_to_string(marker_of(shadow, &format!("redo.{session_id}")))
            .unwrap_or_default()
            .lines()
            .filter(|line| !line.is_empty())
            .map(|line| {
                let mut parts = line.split(' ');
                RedoEntry {
                    tree: parts.next().unwrap_or_default().to_string(),
                    turns: parts
                        .next()
                        .and_then(|turns| turns.parse().ok())
                        .unwrap_or(0),
                }
            })
            .collect()
    }

    fn push_redo(shadow: &Path, session_id: &str, entry: RedoEntry) {
        let mut stack = Self::redo_stack(shadow, session_id);
        stack.insert(0, entry);
        let joined: Vec<String> = stack
            .iter()
            .map(|entry| format!("{} {}", entry.tree, entry.turns))
            .collect();
        let _ = std::fs::write(
            marker_of(shadow, &format!("redo.{session_id}")),
            format!("{}\n", joined.join("\n")),
        );
    }

    fn pop_redo(shadow: &Path, session_id: &str) {
        let mut stack = Self::redo_stack(shadow, session_id);
        if stack.is_empty() {
            return;
        }
        stack.remove(0);
        let marker = marker_of(shadow, &format!("redo.{session_id}"));
        if stack.is_empty() {
            let _ = std::fs::remove_file(marker);
        } else {
            let joined: Vec<String> = stack
                .iter()
                .map(|entry| format!("{} {}", entry.tree, entry.turns))
                .collect();
            let _ = std::fs::write(marker, format!("{}\n", joined.join("\n")));
        }
    }

    /// How many turn snapshot attempts this shadow repo has seen, successful
    /// or not, across every session working the workspace. Each redo entry
    /// carries the count as it stood when it was pushed; a redo that finds
    /// the count has moved knows turns ran in the workspace after the
    /// restore it would step over.
    fn turns_of(shadow: &Path) -> u64 {
        marker_u64(shadow, "turns")
    }

    /// Count one turn snapshot attempt. Runs before anything that can fail,
    /// so a failed or refused attempt invalidates the redo entries just as
    /// a taken one does: the turn ran either way, and its file changes are
    /// what a redo would step over. The caller holds the repo's serial lock
    /// when it can; the two refusals that answer before the lock count
    /// without it, which can only over-count and never let a stale entry
    /// through.
    fn count_turn(shadow: &Path) {
        let marker = marker_of(shadow, "turns");
        if let Some(parent) = marker.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let next = Self::turns_of(shadow).saturating_add(1);
        let _ = std::fs::write(marker, format!("{next}\n"));
    }

    /// Take a snapshot of `workspace` for `session_id` and add it to the
    /// session's chain under `key`: the id of the user message the turn
    /// that follows the snapshot answers, so a rewind to that turn finds
    /// the tree. A snapshot without a key records the state it saw, for
    /// the counts a picker shows and for undoing a restore.
    pub async fn snapshot(
        &self,
        session_id: &str,
        workspace: &Path,
        options: &SnapshotOptions,
        key: Option<&str>,
    ) -> SnapshotStatus {
        match self
            .snapshot_tree(session_id, workspace, options, key)
            .await
        {
            Ok(TreeTaken { first, .. }) => SnapshotStatus::Taken { first },
            Err(TakeFailed::Refused(reason)) => SnapshotStatus::Refused { reason },
            Err(TakeFailed::Failed(reason)) => SnapshotStatus::Failed { reason },
        }
    }

    /// [`Snapshots::snapshot`] with the tree it took, which the spawn of
    /// an isolated child pins as the base its copy starts from.
    async fn snapshot_tree(
        &self,
        session_id: &str,
        workspace: &Path,
        options: &SnapshotOptions,
        key: Option<&str>,
    ) -> Result<TreeTaken, TakeFailed> {
        let Ok(canonical) = std::fs::canonicalize(workspace) else {
            return Err(TakeFailed::Failed(format!(
                "cannot resolve {}",
                workspace.display()
            )));
        };
        let shadow = self.shadow_of(&canonical);
        let limits = options.limits_key();
        if let Some((reason, standing)) = Self::standing_refusal(&shadow)
            && standing == limits
        {
            // A turn ran all the same: its attempt counts against the redo
            // entries, before this returns.
            if key.is_some() {
                Self::count_turn(&shadow);
            }
            return Err(TakeFailed::Refused(reason));
        }
        if let Some(reason) = self.out_of_bounds(&canonical) {
            if key.is_some() {
                Self::count_turn(&shadow);
            }
            self.stamp_refusal(&shadow, &reason, &limits);
            return Err(TakeFailed::Refused(reason));
        }
        let serial = self.lock_for(&shadow);
        let _serial = serial.lock().await;
        // A turn's keyed attempt is counted under the lock, before anything
        // below can fail: taken, failed or refused, the turn ran on the
        // workspace, and a redo over an entry pushed before it would step
        // over the turn's file changes blind.
        if key.is_some() {
            Self::count_turn(&shadow);
        }
        Self::clear_index_lock(&shadow);
        if !shadow.join("objects").is_dir()
            && let Err(reason) = self.ensure_repo(&canonical, &shadow).await
        {
            return Err(TakeFailed::Failed(reason));
        }
        if let Err(reason) = self.write_excludes(&shadow, options) {
            return Err(TakeFailed::Failed(reason));
        }
        // The limits are judged when their values changed, and again every
        // `REJUDGE_EVERY` snapshots, so a workspace that grew past them is
        // caught and one refused under old limits is judged anew. A
        // judgment that failed leaves no marker, so the next turn retries
        // it instead of snapshotting unjudged forever.
        let count = marker_u64(&shadow, "count");
        let judged = marker_lines(&shadow, "judged");
        let due = match &judged {
            None => true,
            Some(lines) => {
                let key = lines.first().map(String::as_str).unwrap_or("");
                let at = lines
                    .get(1)
                    .and_then(|at| at.parse::<u64>().ok())
                    .unwrap_or(0);
                key != limits || count >= at.saturating_add(REJUDGE_EVERY)
            }
        };
        let mut first = false;
        if due {
            match self.judge(&canonical, &shadow, options).await {
                Err(reason) => {
                    Self::clear_index_lock(&shadow);
                    return Err(TakeFailed::Failed(reason));
                }
                Ok(Some(reason)) => {
                    self.stamp_refusal(&shadow, &reason, &limits);
                    return Err(TakeFailed::Refused(reason));
                }
                Ok(None) => {
                    let _ = std::fs::write(
                        marker_of(&shadow, "judged"),
                        format!("{limits}\n{count}\n"),
                    );
                    // A pass clears the refusal, or the marker would block
                    // nothing new (the checks below are gone) yet still
                    // read as standing in `refusal_of` forever.
                    let _ = std::fs::remove_file(marker_of(&shadow, "refused"));
                    first = true;
                }
            }
        }
        let subject = key.unwrap_or(SUBJECT_END);
        let excludes = options.excludes();
        let tree = self
            .add_and_extend_tree(session_id, &shadow, &canonical, subject, &excludes)
            .await;
        match tree {
            Ok(tree) => {
                let _ = std::fs::write(marker_of(&shadow, "count"), format!("{}\n", count + 1));
                // A turn ran on the workspace, so the line of restores
                // before it is history: nothing left to redo over it.
                if key.is_some() {
                    let _ = std::fs::remove_file(marker_of(&shadow, &format!("redo.{session_id}")));
                }
                self.collect_later(&shadow);
                Ok(TreeTaken { first, tree })
            }
            Err(reason) => {
                Self::clear_index_lock(&shadow);
                Err(TakeFailed::Failed(reason))
            }
        }
    }

    /// `git add -A`, `write-tree`, and the tree onto the session's chain.
    /// The exclude list of the moment is stored beside the tree, so a later
    /// restore knows what the tree never held.
    async fn add_and_extend(
        &self,
        session_id: &str,
        shadow: &Path,
        workspace: &Path,
        subject: &str,
        excludes: &[String],
    ) -> Result<(), String> {
        self.add_and_extend_tree(session_id, shadow, workspace, subject, excludes)
            .await
            .map(|_| ())
    }

    /// [`Snapshots::add_and_extend`] with the tree it took, which a
    /// restore pushes onto the session's redo stack.
    async fn add_and_extend_tree(
        &self,
        session_id: &str,
        shadow: &Path,
        workspace: &Path,
        subject: &str,
        excludes: &[String],
    ) -> Result<String, String> {
        self.git(shadow, workspace, &["add", "-A"], None).await?;
        let tree = self
            .git(shadow, workspace, &["write-tree"], None)
            .await?
            .stdout
            .text();
        let tree = tree.trim();
        if tree.len() != 40 {
            return Err(format!("git write-tree said {tree:?}"));
        }
        self.write_excludes_of(shadow, tree, excludes)?;
        self.extend(session_id, shadow, workspace, tree, subject)
            .await?;
        Ok(tree.to_string())
    }

    /// Initialize the shadow repo and stamp it born. No judgment happens
    /// here, so a repo whose first judgment failed stays unjudged and the
    /// next snapshot judges it again.
    async fn ensure_repo(&self, workspace: &Path, shadow: &Path) -> Result<(), String> {
        let init = vec![
            "init".to_string(),
            "--quiet".to_string(),
            "--bare".to_string(),
            "--initial-branch=rb".to_string(),
            shadow.to_string_lossy().into_owned(),
        ];
        // The init runs with the root as its working directory, and git
        // makes the shadow's parents but not one the spec stands in.
        std::fs::create_dir_all(&self.root).map_err(|e| format!("the snapshot root: {e}"))?;
        if let Err(e) = self.run(git_spec(&self.root, &init, &self.blanked)).await {
            return Err(format!("git init: {e}"));
        }
        let note = format!("{}\n", workspace.display());
        std::fs::create_dir_all(shadow.join("info"))
            .and_then(|()| std::fs::write(shadow.join("info").join("rb-workspace"), note))
            .map_err(|e| format!("shadow repo: {e}"))?;
        if marker_u64(shadow, "born") == 0 {
            let now = unix_now();
            let _ = std::fs::write(marker_of(shadow, "born"), format!("{now}\n"));
        }
        Ok(())
    }

    /// Count the workspace's files and bytes, and refuse it when either is
    /// over the limits. `Ok(None)` is a pass; `Ok(Some(reason))` a refusal.
    /// Both the index and the untracked files are counted, so this judges a
    /// workspace the first time and one that grew since.
    async fn judge(
        &self,
        workspace: &Path,
        shadow: &Path,
        options: &SnapshotOptions,
    ) -> Result<Option<String>, String> {
        let mut files = 0u64;
        let mut bytes = 0u64;
        for args in [
            vec!["ls-files", "-z"],
            vec!["ls-files", "--others", "--exclude-standard", "-z"],
        ] {
            let listed = self
                .git(shadow, workspace, &args, None)
                .await
                .map_err(|reason| format!("listing the workspace's files: {reason}"))?;
            for path in listed.stdout.bytes.split(|b| *b == 0) {
                if path.is_empty() {
                    continue;
                }
                files += 1;
                if let Ok(meta) =
                    std::fs::metadata(workspace.join(Path::new(OsStr::from_bytes(path))))
                {
                    bytes += meta.len();
                }
            }
        }
        if files > options.max_files {
            return Ok(Some(format!(
                "the workspace has {files} files, over the {} of rb.opt.snapshots.max_files",
                options.max_files
            )));
        }
        if bytes > options.max_bytes {
            return Ok(Some(format!(
                "the workspace holds {} MiB of files, over the {} MiB of \
                 rb.opt.snapshots.max_bytes",
                bytes / (1024 * 1024),
                options.max_bytes / (1024 * 1024)
            )));
        }
        Ok(None)
    }

    /// The built-in and the configured exclude patterns, into the shadow
    /// repo's `info/exclude`. Rewritten at every snapshot, so a session's
    /// `rb.opt.snapshots.exclude` takes effect at its next turn.
    fn write_excludes(&self, shadow: &Path, options: &SnapshotOptions) -> Result<(), String> {
        let mut text = String::from("# written by rustbucket; edits are overwritten\n");
        for pattern in options.excludes() {
            text.push_str(&pattern);
            text.push('\n');
        }
        std::fs::create_dir_all(shadow.join("info"))
            .and_then(|()| std::fs::write(shadow.join("info").join("exclude"), text))
            .map_err(|e| format!("write excludes: {e}"))
    }

    /// The exclude list `tree` was taken under, stored beside it in the
    /// shadow repo's own directory, one pattern per line.
    fn write_excludes_of(
        &self,
        shadow: &Path,
        tree: &str,
        excludes: &[String],
    ) -> Result<(), String> {
        let dir = shadow.join("excludes-of");
        std::fs::create_dir_all(&dir).map_err(|e| format!("store the snapshot's excludes: {e}"))?;
        let mut text = String::new();
        for pattern in excludes {
            if pattern.contains('\n') || pattern.contains('\0') {
                continue;
            }
            text.push_str(pattern);
            text.push('\n');
        }
        std::fs::write(dir.join(tree), text)
            .map_err(|e| format!("store the snapshot's excludes: {e}"))
    }

    fn excludes_of(shadow: &Path, tree: &str) -> Vec<String> {
        std::fs::read_to_string(shadow.join("excludes-of").join(tree))
            .unwrap_or_default()
            .lines()
            .filter(|line| !line.is_empty())
            .map(str::to_string)
            .collect()
    }

    /// Add `tree` to the session's chain as a commit with `subject`, and
    /// move the ref to it.
    async fn extend(
        &self,
        session_id: &str,
        shadow: &Path,
        workspace: &Path,
        tree: &str,
        subject: &str,
    ) -> Result<(), String> {
        let reference = format!("refs/rb/{session_id}");
        let head = self
            .git(
                shadow,
                workspace,
                &["rev-parse", "--verify", "--quiet", &reference],
                None,
            )
            .await
            .ok()
            .map(|out| out.stdout.text())
            .filter(|head| head.len() == 40);
        let mut args = vec!["commit-tree".to_string(), tree.to_string()];
        if let Some(head) = head {
            args.push("-p".to_string());
            args.push(head);
        }
        args.push("-m".to_string());
        args.push(subject.to_string());
        let commit = self
            .git_owned(shadow, workspace, &args)
            .await?
            .stdout
            .text();
        self.git(
            shadow,
            workspace,
            &["update-ref", &reference, &commit],
            None,
        )
        .await?;
        Ok(())
    }

    /// Put the files of the snapshot taken before `message_id`'s turn back,
    /// remove what that tree does not have, and leave ignored paths alone.
    /// The workspace as it is now is snapshotted first, on the same chain,
    /// so the restore can be undone with [`Snapshots::redo`].
    pub async fn restore(
        &self,
        session_id: &str,
        workspace: &Path,
        options: &SnapshotOptions,
        message_id: &str,
    ) -> RestoreOutcome {
        let Ok(canonical) = std::fs::canonicalize(workspace) else {
            return RestoreOutcome::Unavailable(format!("cannot resolve {}", workspace.display()));
        };
        let shadow = self.shadow_of(&canonical);
        if !shadow.join("objects").is_dir() {
            return RestoreOutcome::Unavailable(
                "no file snapshots were taken for this workspace".into(),
            );
        }
        let serial = self.lock_for(&shadow);
        let _serial = serial.lock().await;
        Self::clear_index_lock(&shadow);
        if let Err(reason) = self.write_excludes(&shadow, options) {
            return RestoreOutcome::Unavailable(reason);
        }
        let chain = match self.walk(session_id, &shadow, &canonical).await {
            Ok(chain) => chain,
            Err(reason) => return RestoreOutcome::Unavailable(reason),
        };
        // The oldest snapshot keyed by the turn: the boundary the rewind
        // goes back to.
        let Some(target) = chain
            .iter()
            .rev()
            .find(|commit| commit.subject == message_id)
            .map(|commit| commit.tree.clone())
        else {
            return RestoreOutcome::Unavailable(
                "no file snapshot was taken before that turn".into(),
            );
        };
        // Boxed: the restore's poll chain of git calls is deep, and a
        // future the size of all of it would ride on every frame above.
        Box::pin(self.restore_chain(RestoreCall {
            session_id,
            workspace: &canonical,
            shadow: &shadow,
            options,
            target: &target,
            push_current: true,
            only: None,
            judged: None,
        }))
        .await
    }

    /// Put the files back the way they were right before the last code
    /// restore, without looking for a turn: the top of the session's redo
    /// stack, which that restore pushed and this pops. No new state is
    /// taken, so redoing again reaches the restore before that one:
    /// undo, undo, redo, redo walks the same line of states back and
    /// forth. A turn's keyed snapshot empties the stack, and a redo whose
    /// entry the shadow repo has counted a later attempt against — another
    /// session's turn, or this one's on a failed or refused snapshot —
    /// refuses, so a redo never steps over work done after the restore it
    /// undoes.
    pub async fn redo(
        &self,
        session_id: &str,
        workspace: &Path,
        options: &SnapshotOptions,
    ) -> RestoreOutcome {
        let Ok(canonical) = std::fs::canonicalize(workspace) else {
            return RestoreOutcome::Unavailable(format!("cannot resolve {}", workspace.display()));
        };
        let shadow = self.shadow_of(&canonical);
        if !shadow.join("objects").is_dir() {
            return RestoreOutcome::Unavailable(
                "no file snapshots were taken for this workspace".into(),
            );
        }
        let serial = self.lock_for(&shadow);
        let _serial = serial.lock().await;
        // The stack is read under the lock, so an attempt another session
        // started before it cannot slip between the read and the restore.
        let Some(entry) = Self::redo_stack(&shadow, session_id).first().cloned() else {
            return RestoreOutcome::Unavailable("no code restore to put back".into());
        };
        if Self::turns_of(&shadow) > entry.turns {
            return RestoreOutcome::Unavailable(REDO_STALE.to_string());
        }
        Self::clear_index_lock(&shadow);
        if let Err(reason) = self.write_excludes(&shadow, options) {
            return RestoreOutcome::Unavailable(reason);
        }
        let outcome = Box::pin(self.restore_chain(RestoreCall {
            session_id,
            workspace: &canonical,
            shadow: &shadow,
            options,
            target: &entry.tree,
            push_current: false,
            only: None,
            judged: None,
        }))
        .await;
        if matches!(outcome, RestoreOutcome::Restored(_)) {
            Self::pop_redo(&shadow, session_id);
        }
        outcome
    }

    /// The shadow repo of a workspace, or why it cannot be resolved.
    fn shadow_of_workspace(&self, workspace: &Path) -> Result<PathBuf, String> {
        let canonical = std::fs::canonicalize(workspace)
            .map_err(|e| format!("cannot resolve {}: {e}", workspace.display()))?;
        Ok(self.shadow_of(&canonical))
    }

    /// The shadow repo a workspace's snapshots and agent worktrees live in.
    /// Resolving it needs the workspace, but the path it returns keeps
    /// working after the workspace moves or goes away: it is under the data
    /// directory, not under the workspace.
    pub fn shadow_for(&self, workspace: &Path) -> Result<PathBuf, String> {
        self.shadow_of_workspace(workspace)
    }

    /// Whether the git this store runs is new enough for the worktrees an
    /// isolated child's workspace is made of:
    /// [`MIN_GIT_FOR_WORKTREES`] names how new. Probed once per store; a
    /// probe that fails says no.
    pub async fn worktrees_supported(&self) -> bool {
        let cached = *self.git_version.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(version) = cached {
            return version.is_some_and(|v| v >= MIN_GIT_FOR_WORKTREES);
        }
        let args = vec!["--version".to_string()];
        let spec = git_spec(Path::new("/"), &args, &self.blanked)
            .timeout(Duration::from_secs(10))
            .max_output_bytes(4096);
        let version = match Box::pin(self.exec.capture(spec, None)).await {
            Ok(ExecOutcome::Completed(out)) if out.exit.success() => {
                parse_git_version(&out.stdout.text())
            }
            _ => None,
        };
        *self.git_version.lock().unwrap_or_else(|e| e.into_inner()) = Some(version);
        version.is_some_and(|v| v >= MIN_GIT_FOR_WORKTREES)
    }

    /// Take a snapshot of `workspace` for `parent_session_id` and pin the
    /// tree it took as the base of `child_session_id`'s isolated copy: one
    /// parentless commit under `refs/rb/agents/<child_session_id>`, a ref
    /// the store's gc treats like a session chain's, so the tree stays
    /// reachable while the child exists. The commit is what the copy is
    /// checked out at and what its changes are diffed against; the
    /// [`AgentBase`] it comes with names the excluded names whose tracked
    /// files the limits kept out of it.
    pub async fn agent_base(
        &self,
        parent_session_id: &str,
        child_session_id: &str,
        workspace: &Path,
        options: &SnapshotOptions,
    ) -> Result<AgentBase, WorktreeError> {
        let TreeTaken { tree, .. } = self
            .snapshot_tree(parent_session_id, workspace, options, None)
            .await
            .map_err(|failed| match failed {
                TakeFailed::Refused(reason) => WorktreeError::Refused(reason),
                TakeFailed::Failed(reason) => WorktreeError::Failed(reason),
            })?;
        let shadow = self
            .shadow_of_workspace(workspace)
            .map_err(WorktreeError::Failed)?;
        // The excludes keep snapshots small, but the copy is checked out of
        // this tree: a tracked `build/generated.rs` it lacks is a workspace
        // the child cannot build in, so the tracked files under the
        // excluded names go back in before the base is pinned — unless
        // together they are over the snapshot limits, in which case they
        // are named as skipped and the copy goes without them.
        let (tree, skipped) = self
            .tracked_complete_tree(&shadow, workspace, child_session_id, &tree, options)
            .await
            .map_err(WorktreeError::Failed)?;
        let canonical = std::fs::canonicalize(workspace).map_err(|e| {
            WorktreeError::Failed(format!("cannot resolve {}: {e}", workspace.display()))
        })?;
        let commit = self
            .git_owned(
                &shadow,
                &canonical,
                &[
                    "commit-tree".to_string(),
                    tree,
                    "-m".to_string(),
                    format!("agent base {child_session_id}"),
                ],
            )
            .await
            .map_err(WorktreeError::Failed)?
            .stdout
            .text();
        let commit = commit.trim().to_string();
        if commit.len() != 40 {
            return Err(WorktreeError::Failed(format!(
                "git commit-tree said {commit:?}"
            )));
        }
        let reference = format!("refs/rb/agents/{child_session_id}");
        self.git(
            &shadow,
            &canonical,
            &["update-ref", &reference, &commit],
            None,
        )
        .await
        .map_err(WorktreeError::Failed)?;
        Ok(AgentBase { commit, skipped })
    }

    /// `tree` with the workspace's tracked files under the excluded names
    /// layered back in — as long as they are not, together, over the
    /// snapshot limits, in which case the tree stands and the excluded
    /// names they sit under are returned as skipped. The tracked names come
    /// from the workspace's own repository (`git ls-files`, through
    /// [`Snapshots::tracked_files_of`]): a workspace that is not a
    /// repository has nothing tracked to bring back, and a workspace that
    /// is itself an isolated copy brings back its own base, which is
    /// exactly its starting point. A name is matched wherever it sits in
    /// the path, the way the exclude list itself matches when the tree is
    /// taken; only plain directory names are matched — the built-in
    /// excludes are those, and a glob pattern a user adds names no tracked
    /// file worth failing a spawn over. The files are added through a
    /// scratch index the call removes after, so the shadow's own index and
    /// the tree the excludes did produce stay as they were.
    async fn tracked_complete_tree(
        &self,
        shadow: &Path,
        workspace: &Path,
        child_session_id: &str,
        tree: &str,
        options: &SnapshotOptions,
    ) -> Result<(String, Vec<SkippedPath>), String> {
        // A repository that cannot be asked (no `.git`, or git refuses it)
        // has nothing tracked to bring back, which is a fine answer, not a
        // failure.
        let Some(listed) = self.tracked_files_of(workspace).await else {
            return Ok((tree.to_string(), Vec::new()));
        };
        let excludes = options.excludes();
        let mut tracked: Vec<u8> = Vec::new();
        let mut files = 0u64;
        let mut bytes = 0u64;
        let mut names: Vec<String> = Vec::new();
        for path in listed.split('\0').filter(|path| !path.is_empty()) {
            let Some(name) = excluded_ancestor(path, &excludes) else {
                continue;
            };
            tracked.extend_from_slice(path.as_bytes());
            tracked.push(0);
            files += 1;
            if let Ok(meta) = std::fs::metadata(workspace.join(path)) {
                bytes += meta.len();
            }
            if !names.contains(&name) {
                names.push(name);
            }
        }
        if tracked.is_empty() {
            return Ok((tree.to_string(), Vec::new()));
        }
        // The snapshot limits that judged the workspace judge these too:
        // the judge does not see them (they are excluded from its listing),
        // and a repository with a committed `node_modules/` must not be
        // hashed whole into every isolated copy. Over either limit nothing
        // is layered: the names are named as skipped and the child knows
        // what its copy lacks.
        if files > options.max_files || bytes > options.max_bytes {
            names.sort();
            tracing::warn!(
                workspace = %workspace.display(),
                files,
                bytes,
                "tracked files under excluded names were over the snapshot limits"
            );
            return Ok((
                tree.to_string(),
                names
                    .into_iter()
                    .map(|name| SkippedPath::new(name, SKIPPED_OVER_SNAPSHOT_LIMITS))
                    .collect(),
            ));
        }
        let index = shadow.join(format!("index-agent-{child_session_id}"));
        let _ = std::fs::remove_file(&index);
        let layered = async {
            self.git_scratch_index(shadow, workspace, &["read-tree", tree], &index, None)
                .await?;
            self.git_scratch_index(
                shadow,
                workspace,
                &[
                    "add",
                    "--force",
                    "--all",
                    "--pathspec-from-file=-",
                    "--pathspec-file-nul",
                ],
                &index,
                Some(&tracked),
            )
            .await?;
            self.git_scratch_index(shadow, workspace, &["write-tree"], &index, None)
                .await
        }
        .await;
        let _ = std::fs::remove_file(&index);
        let complete = layered?.stdout.text();
        let complete = complete.trim().to_string();
        if complete.len() != 40 {
            return Err(format!("git write-tree said {complete:?}"));
        }
        // The complete tree holds what the excludes would drop too, so its
        // record of what a tree left out says nothing was left out.
        self.write_excludes_of(shadow, &complete, &[])?;
        Ok((complete, Vec::new()))
    }

    /// Check out `commit` as a detached worktree at `dir`, from the shadow
    /// repo of `workspace`. The worktree's admin dir lives inside the
    /// shadow (`worktrees/<name of dir>`), so the parent's real `.git` is
    /// never entered and the copy has no history of its own: `git status`
    /// in it shows the child's changes against `commit` and nothing else.
    /// `dir` must not exist.
    pub async fn worktree_add(
        &self,
        workspace: &Path,
        dir: &Path,
        commit: &str,
    ) -> Result<(), String> {
        let shadow = self.shadow_of_workspace(workspace)?;
        let serial = self.lock_for(&shadow);
        let _serial = serial.lock().await;
        Self::clear_index_lock(&shadow);
        self.git_dir(
            &shadow,
            &[
                "worktree",
                "add",
                "--detach",
                &dir.to_string_lossy(),
                commit,
            ],
        )
        .await
        .map(|_| ())
    }

    /// The files changed in the worktree at `dir` against `base`: every
    /// path with a status and its line counts, `None` where the file is
    /// binary, and whether a change touched only the file's mode. The
    /// worktree's own index is brought up to date first, so a child that
    /// never ran `git add` still has its work listed — and the tracked
    /// files the base holds under an excluded name are updated like any
    /// tracked file, since ignore rules only gate untracked ones. Paths at
    /// or under a nested repository of the workspace — a gitlink in the
    /// base tree, which the copy holds as an empty directory and whose
    /// contents git stages nothing under — are listed as skipped instead,
    /// from the tree and from a walk of the directory itself: nothing
    /// inside one was ever copied, so the diff there says nothing the
    /// parent can use.
    pub async fn worktree_changes(
        &self,
        shadow: &Path,
        dir: &Path,
        base: &str,
    ) -> Result<WorktreeDiff, String> {
        let admin = worktree_admin(shadow, dir);
        if !admin.is_dir() {
            return Err(format!(
                "the isolated workspace {} is not a worktree of the snapshot repo",
                dir.display()
            ));
        }
        let serial = self.lock_for(shadow);
        let _serial = serial.lock().await;
        Self::clear_index_lock(&admin);
        self.git(&admin, dir, &["add", "-A"], None).await?;
        // The nested repositories of the base: their content never made it
        // into the copy, so they are named as skipped, and the diff entries
        // under them (the gitlink's deletion beside whatever the child wrote
        // into the empty directory) are kept out of `files`.
        let listed = self
            .git_dir(shadow, &["ls-tree", "-r", "-z", base])
            .await?
            .stdout
            .text();
        let gitlinks: Vec<String> = listed
            .split('\0')
            .filter(|entry| !entry.is_empty())
            .filter_map(|entry| {
                let (meta, path) = entry.split_once('\t')?;
                let mut fields = meta.split(' ');
                let _mode = fields.next()?;
                (fields.next()? == "commit").then(|| path.to_string())
            })
            .collect();
        let mut skipped: Vec<SkippedPath> = gitlinks
            .iter()
            .map(|path| SkippedPath::new(path, SKIPPED_NESTED_REPO))
            .collect();
        let tree = self
            .git(&admin, dir, &["write-tree"], None)
            .await?
            .stdout
            .text();
        let tree = tree.trim().to_string();
        if tree.len() != 40 {
            return Err(format!("git write-tree said {tree:?}"));
        }
        let counts = self
            .git_dir(
                shadow,
                &[
                    "diff-tree",
                    "--numstat",
                    "-z",
                    "-r",
                    "--no-renames",
                    base,
                    &tree,
                ],
            )
            .await?
            .stdout
            .text();
        let mut lines: HashMap<String, (Option<u64>, Option<u64>)> = HashMap::new();
        for entry in counts.split('\0') {
            let mut fields = entry.splitn(3, '\t');
            let (added, removed, path) = match (fields.next(), fields.next(), fields.next()) {
                (Some(added), Some(removed), Some(path)) if !path.is_empty() => {
                    (added, removed, path)
                }
                _ => continue,
            };
            let count = |field: &str| (field != "-").then(|| field.parse::<u64>().ok()).flatten();
            lines.insert(path.to_string(), (count(added), count(removed)));
        }
        // The raw diff carries each path's status letter and both modes,
        // which is where a mode-only change (a `chmod`) shows: the counts
        // say zero because no byte moved.
        let raw = self
            .git_dir(
                shadow,
                &[
                    "diff-tree",
                    "--raw",
                    "-z",
                    "-r",
                    "--no-renames",
                    base,
                    &tree,
                ],
            )
            .await?
            .stdout
            .text();
        let mut files: Vec<FileChange> = Vec::new();
        let mut fields = raw.split('\0');
        while let (Some(meta), Some(path)) = (fields.next(), fields.next()) {
            if path.is_empty() {
                break;
            }
            let Some(info) = meta.strip_prefix(':') else {
                continue;
            };
            let mut parts = info.split(' ');
            let (old_mode, new_mode, letter) = match (parts.next(), parts.next(), parts.nth(2)) {
                (Some(old_mode), Some(new_mode), Some(letter)) => (old_mode, new_mode, letter),
                _ => continue,
            };
            let under_gitlink = gitlinks.iter().any(|gitlink| {
                path == gitlink
                    || path
                        .strip_prefix(gitlink.as_str())
                        .is_some_and(|rest| rest.starts_with('/'))
            });
            if under_gitlink {
                let entry = SkippedPath::new(path, SKIPPED_NESTED_REPO);
                if !skipped.contains(&entry) {
                    skipped.push(entry);
                }
                continue;
            }
            let status = match letter {
                "A" => "added",
                "D" => "removed",
                _ => "modified",
            };
            let (added, removed) = lines.remove(path).unwrap_or((None, None));
            // A restore's temp file, one a crash left in the parent before
            // the copy was made and the exclude file still names, or one
            // the copy itself picked up: never the child's change.
            let file_name = path.rsplit('/').next().unwrap_or(path);
            if at::temp_pid(file_name.as_bytes()).is_some() {
                continue;
            }
            files.push(FileChange {
                path: path.to_string(),
                status,
                added,
                removed,
                // An entry with a file on only one side says nothing about
                // a mode change: `000000` is the missing side, not a mode.
                mode_changed: !matches!(letter, "A" | "D") && old_mode != new_mode,
            });
        }
        // Files the child wrote inside a nested repository's directory
        // never reach the diff — git stages nothing under a gitlink — so
        // each directory is walked and every file in it is named as
        // skipped: dropped silently is what they were before.
        for gitlink in &gitlinks {
            for rel in files_under(&dir.join(gitlink)) {
                let entry = SkippedPath::new(format!("{gitlink}/{rel}"), SKIPPED_NESTED_REPO);
                if !skipped.contains(&entry) {
                    skipped.push(entry);
                }
            }
        }
        // What the copy holds for each changed path, as blob oids: a
        // caller that took a path can tell whether the copy moved since.
        // A deleted path has no entry.
        let changed: HashSet<&str> = files.iter().map(|file| file.path.as_str()).collect();
        let mut blobs: HashMap<String, String> = HashMap::new();
        let listed_tree = self
            .git_dir(shadow, &["ls-tree", "-r", "-z", &tree])
            .await?
            .stdout
            .text();
        for entry in listed_tree.split('\0') {
            let Some((meta, path)) = entry.split_once('\t') else {
                continue;
            };
            if !changed.contains(path) {
                continue;
            }
            let Some(oid) = meta.split(' ').nth(2) else {
                continue;
            };
            blobs.insert(path.to_string(), oid.to_string());
        }
        Ok(WorktreeDiff {
            files,
            skipped,
            blobs,
        })
    }

    /// Remove the worktree at `dir` and everything git keeps for it in the
    /// shadow repo. `--force`: an unfinished child may hold uncommitted
    /// work, and the copy is going either way. A worktree whose directory
    /// is already gone but whose admin dir lingers is pruned and counts as
    /// removed.
    pub async fn worktree_remove(&self, workspace: &Path, dir: &Path) -> Result<(), String> {
        let shadow = self.shadow_of_workspace(workspace)?;
        self.worktree_remove_in(&shadow, dir).await
    }

    /// [`Snapshots::worktree_remove`] with the shadow repo named directly,
    /// which keeps working once the workspace itself is gone.
    pub async fn worktree_remove_in(&self, shadow: &Path, dir: &Path) -> Result<(), String> {
        let serial = self.lock_for(shadow);
        let _serial = serial.lock().await;
        let removed = self
            .git_dir(
                shadow,
                &["worktree", "remove", "--force", &dir.to_string_lossy()],
            )
            .await;
        match removed {
            Ok(_) => Ok(()),
            Err(reason) => {
                let _ = self.git_dir(shadow, &["worktree", "prune"]).await;
                if !worktree_admin(shadow, dir).is_dir() && !dir.exists() {
                    return Ok(());
                }
                Err(reason)
            }
        }
    }

    /// Delete the ref pinning a child's base commit. Its objects join the
    /// store's gc once nothing else reaches them.
    pub async fn unpin_agent_base(
        &self,
        workspace: &Path,
        child_session_id: &str,
    ) -> Result<(), String> {
        let shadow = self.shadow_of_workspace(workspace)?;
        self.unpin_agent_base_in(&shadow, child_session_id).await
    }

    /// [`Snapshots::unpin_agent_base`] with the shadow repo named directly.
    pub async fn unpin_agent_base_in(
        &self,
        shadow: &Path,
        child_session_id: &str,
    ) -> Result<(), String> {
        self.git_dir(
            shadow,
            &[
                "update-ref",
                "-d",
                &format!("refs/rb/agents/{child_session_id}"),
            ],
        )
        .await
        .map(|_| ())
    }

    /// Apply the changes an isolated child made in its copy to the parent's
    /// `workspace`, restricted to `asked`: a three-way merge of the pinned
    /// base, the parent's state now and the child's copy, whose result goes
    /// back through the same restore a rewind uses — literal pathspecs, the
    /// ignore rules of the moment, protected paths and symlinked parents
    /// included — so no path is written by any hand but git's.
    /// `held_before` names the paths an earlier apply of the same copy
    /// already wrote, with the blob the copy held for each (`None` for a
    /// removal): a path the workspace still holds as that apply left it is
    /// merged against the base, not against the earlier answer, so a child
    /// that resumed and re-edited comes over.
    ///
    /// The parent's state is snapshotted first, on its own chain and pushed
    /// onto its redo stack, so an apply is undone by `/redo` and by the
    /// rewind of the turn it ran in. A merge that does not settle an asked
    /// path applies nothing and names the paths; the parent can ask again
    /// without them, or read the child's file in the copy and edit its own.
    /// Nothing touches the copy or its ref: taking them away is the
    /// caller's decision once their changes are all applied or discarded.
    pub async fn worktree_apply(
        &self,
        session_id: &str,
        workspace: &Path,
        options: &SnapshotOptions,
        child: &WorktreeChild,
        asked: &[String],
        held_before: &HashMap<String, Option<String>>,
    ) -> ApplyOutcome {
        let unavailable = |reason: String| ApplyOutcome::Unavailable(reason);
        let Ok(canonical) = std::fs::canonicalize(workspace) else {
            return unavailable(format!("cannot resolve {}", workspace.display()));
        };
        sweep_journaled_leftovers(&self.root);
        let (shadow, dir, base) = (&child.shadow, &child.dir, child.base.as_str());
        let admin = worktree_admin(shadow, dir);
        if !admin.is_dir() {
            return unavailable(format!(
                "the isolated workspace {} is not a worktree of the snapshot repo",
                dir.display()
            ));
        }
        // The parent's state now, judged and on its chain: the merge's own
        // side, and the state an undo of the apply goes back to.
        let taken = match self
            .snapshot_tree(session_id, &canonical, options, None)
            .await
        {
            Ok(TreeTaken { tree, .. }) => tree,
            Err(TakeFailed::Refused(reason)) | Err(TakeFailed::Failed(reason)) => {
                return unavailable(reason);
            }
        };
        // From here the repo's serial lock is held across the merge and the
        // restore, so nothing another session started in between can slide
        // between the tree the merge judges and the files the restore
        // writes: when the index moved, the state is taken again under the
        // lock.
        let serial = self.lock_for(shadow);
        let _serial = serial.lock().await;
        Self::clear_index_lock(shadow);
        if let Err(reason) = self.write_excludes(shadow, options) {
            return unavailable(reason);
        }
        let staged = match self.git(shadow, &canonical, &["write-tree"], None).await {
            Ok(out) => out.stdout.text().trim().to_string(),
            Err(reason) => return unavailable(reason),
        };
        let plain = if staged == taken {
            taken
        } else {
            match self
                .add_and_extend_tree(
                    session_id,
                    shadow,
                    &canonical,
                    SUBJECT_END,
                    &options.excludes(),
                )
                .await
            {
                Ok(tree) => tree,
                Err(reason) => return unavailable(reason),
            }
        };
        // The child's copy as a tree, and both sides as parentless commits:
        // what `merge-tree` works on. The copy's index is its own, so
        // staging it leaves the shadow's index exactly the state the merge
        // judges.
        if let Err(reason) = self.git(&admin, dir, &["add", "-A"], None).await {
            return unavailable(format!("staging the child's workspace: {reason}"));
        }
        let child_tree = match self.git(&admin, dir, &["write-tree"], None).await {
            Ok(out) => out.stdout.text().trim().to_string(),
            Err(reason) => return unavailable(format!("staging the child's workspace: {reason}")),
        };
        // The tracked files under excluded names that the base and the copy
        // hold but a plain snapshot does not: layered into the merge's
        // parent side, so a child that edited one is not read as deleting
        // it. The layering is for the merge only: the apply's judged side
        // is the plain snapshot, which never held the name, so such a
        // path always answers changed-during at the last check below (the
        // diff reads its tree entry as a deletion, the absent arm reads
        // the tracked file sitting in the workspace) and the apply can
        // never write it. A name children must edit belongs off the
        // snapshot excludes, not layered.
        let (mut parent_side, _) = match self
            .tracked_complete_tree(shadow, &canonical, session_id, &plain, options)
            .await
        {
            Ok(complete) => complete,
            Err(reason) => return unavailable(reason),
        };
        // Paths an earlier apply of this copy wrote and the workspace still
        // holds as it left them — the snapshot side names the blob the
        // marker recorded — are this apply's own to write again, not the
        // user's: for them the merge's parent side is reset to the base, so
        // a child that resumed and re-edited has its new edit merged against
        // what the child started from, instead of conflicting with the
        // parent side's copy of the earlier answer. A path the user changed
        // since the earlier apply names a different blob than the marker's,
        // keeps its user state on the parent side, and still conflicts.
        let snapshot_side = parent_side.clone();
        let candidates: Vec<(&String, &Option<String>)> = held_before
            .iter()
            .filter(|(path, _)| asked.contains(path))
            .collect();
        if !candidates.is_empty() {
            let mut listing = vec!["ls-tree", "-z", parent_side.as_str(), "--"];
            listing.extend(candidates.iter().map(|(path, _)| path.as_str()));
            let present = match self.git_dir(shadow, &listing).await {
                Ok(out) => ls_tree_blobs(&out.stdout.text()),
                Err(reason) => return unavailable(reason),
            };
            let held = |path: &str, blob: &Option<String>| match (blob, present.get(path)) {
                (Some(blob), Some(mode_oid)) => mode_oid.split(' ').nth(1) == Some(blob),
                (None, None) => true,
                _ => false,
            };
            let owned: Vec<Vec<u8>> = candidates
                .iter()
                .filter(|(path, blob)| held(path, blob))
                .map(|(path, _)| path.as_bytes().to_vec())
                .collect();
            if !owned.is_empty() {
                let owned_names: Vec<String> = owned.iter().map(|path| lossy(path)).collect();
                let mut listing: Vec<&str> = vec!["ls-tree", "-z", base, "--"];
                listing.extend(owned_names.iter().map(String::as_str));
                let at_base = match self.git_dir(shadow, &listing).await {
                    Ok(out) => ls_tree_blobs(&out.stdout.text()),
                    Err(reason) => return unavailable(reason),
                };
                // `"<mode> <oid> <stage>\t<path>"`, NUL apart: a zero mode
                // and oid removes the path, which is the base's own state
                // for a path the child created.
                let mut info = Vec::new();
                for (path, name) in owned.iter().zip(&owned_names) {
                    match at_base.get(name) {
                        Some(mode_oid) => {
                            info.extend_from_slice(mode_oid.as_bytes());
                            info.extend_from_slice(b" 0\t");
                        }
                        None => info
                            .extend_from_slice(b"0 0000000000000000000000000000000000000000 0\t"),
                    }
                    info.extend_from_slice(path);
                    info.push(0);
                }
                let index = shadow.join(format!("index-owned-{session_id}"));
                let _ = std::fs::remove_file(&index);
                let built = async {
                    self.git_scratch_index(
                        shadow,
                        &canonical,
                        &["read-tree", parent_side.as_str()],
                        &index,
                        None,
                    )
                    .await?;
                    self.git_scratch_index(
                        shadow,
                        &canonical,
                        &["update-index", "-z", "--index-info"],
                        &index,
                        Some(&info),
                    )
                    .await?;
                    self.git_scratch_index(shadow, &canonical, &["write-tree"], &index, None)
                        .await
                }
                .await;
                let _ = std::fs::remove_file(&index);
                match built {
                    Ok(out) => parent_side = out.stdout.text().trim().to_string(),
                    Err(reason) => {
                        return unavailable(format!("resetting the parent side: {reason}"));
                    }
                }
                if parent_side.len() != 40 {
                    return unavailable(format!("git write-tree said {parent_side:?}"));
                }
            }
        }
        fn commit_of(tree: &str) -> Vec<String> {
            vec![
                "commit-tree".to_string(),
                tree.to_string(),
                "-m".to_string(),
                "apply".to_string(),
            ]
        }
        let side = |label: &str, what: &str| unavailable(format!("{label}: {what}"));
        let parent_commit = match self
            .git_owned(shadow, &canonical, &commit_of(&parent_side))
            .await
        {
            Ok(out) => out.stdout.text().trim().to_string(),
            Err(reason) => return side("committing the parent's state", &reason),
        };
        if parent_commit.len() != 40 {
            return side("git commit-tree said", &parent_commit);
        }
        let child_commit = match self
            .git_owned(shadow, &canonical, &commit_of(&child_tree))
            .await
        {
            Ok(out) => out.stdout.text().trim().to_string(),
            Err(reason) => return side("committing the child's workspace", &reason),
        };
        if child_commit.len() != 40 {
            return side("git commit-tree said", &child_commit);
        }
        // The three-way merge. Nothing touches a work tree: `--write-tree`
        // answers with the merged tree, and exit 1 comes with the paths it
        // did not settle.
        let merged = match self
            .git_dir_expect(
                shadow,
                &[
                    "merge-tree",
                    "--write-tree",
                    "--name-only",
                    // NUL apart, no C-style quoting: a path like `café.txt`
                    // or one holding a tab or a newline is the bytes it is,
                    // so it matches the asked path it names. Without `-z`
                    // git quotes every such path (`"caf\303\251.txt"`), the
                    // match never holds, and a conflict on it slips through
                    // as a clean apply that writes the merge's markers into
                    // the workspace.
                    "-z",
                    // Rename detection off: a rename is then a delete and
                    // an add, two asked paths of their own, and never a
                    // silent move of the parent's edit of the renamed-from
                    // file into the renamed-to one — which, asked for the
                    // from-path alone, applied the deletion while the edit
                    // was written nowhere.
                    "-X",
                    "no-renames",
                    "--merge-base",
                    base,
                    &parent_commit,
                    &child_commit,
                ],
                &[0, 1],
            )
            .await
        {
            Ok(out) => out.stdout.bytes,
            Err(reason) => return unavailable(format!("merging the child's changes: {reason}")),
        };
        // The tree first, then the conflicted paths, then an empty token
        // and git's own messages, which are none of this apply's business.
        let mut parts = merged.split(|byte| *byte == 0);
        let Some(tree) = parts.next() else {
            return unavailable("git merge-tree said nothing".into());
        };
        let merged_tree = String::from_utf8_lossy(tree).trim().to_string();
        if merged_tree.len() != 40 {
            return unavailable(format!("git merge-tree said {merged_tree:?}"));
        }
        let conflicts: Vec<String> = parts
            .take_while(|path| !path.is_empty())
            .map(lossy)
            .collect();
        // What the merge would change in the workspace, from the parent's
        // side to the merged tree: `A` is a path the merge brings in (write
        // it back), `D` one it removes.
        let diff = match self
            .git_dir(
                shadow,
                &[
                    "diff-tree",
                    "--no-renames",
                    "--name-status",
                    "-r",
                    "-z",
                    &parent_commit,
                    &merged_tree,
                ],
            )
            .await
        {
            Ok(out) => out,
            Err(reason) => return unavailable(reason),
        };
        let entries = parse_name_status(&diff.stdout.bytes);
        // Restrict to what was asked for. A conflict among the asked paths
        // refuses the whole apply; one outside them is not the parent's
        // business, and is never written either way.
        let asked: HashSet<Vec<u8>> = asked.iter().map(|path| path.as_bytes().to_vec()).collect();
        let blocking: Vec<String> = conflicts
            .iter()
            .filter(|path| asked.contains(path.as_bytes()))
            .cloned()
            .collect();
        if !blocking.is_empty() {
            return ApplyOutcome::Conflicted {
                conflicts: blocking,
            };
        }
        let write: Vec<DiffEntry> = entries
            .into_iter()
            .filter(|entry| asked.contains(&entry.path))
            .collect();
        // An asked deletion of a path the parent changed since the child
        // started is a modify/delete conflict, whatever the merge made of
        // it: applied silently, it would take the user's edit away and
        // write nothing anywhere.
        if write.iter().any(|entry| entry.status == b'D') {
            let parent_changed = match self
                .git_dir(
                    shadow,
                    &[
                        "diff-tree",
                        "--no-renames",
                        "--name-only",
                        "-z",
                        "-r",
                        base,
                        &parent_commit,
                    ],
                )
                .await
            {
                Ok(out) => out
                    .stdout
                    .bytes
                    .split(|byte| *byte == 0)
                    .filter(|path| !path.is_empty())
                    .map(|path| path.to_vec())
                    .collect::<HashSet<Vec<u8>>>(),
                Err(reason) => return unavailable(reason),
            };
            let deletions: Vec<String> = write
                .iter()
                .filter(|entry| entry.status == b'D' && parent_changed.contains(&entry.path))
                .map(|entry| lossy(&entry.path))
                .collect();
            if !deletions.is_empty() {
                return ApplyOutcome::Conflicted {
                    conflicts: deletions,
                };
            }
        }
        // Asked paths the diff does not name are ones the workspace
        // already holds the merge's answer for — the parent made the
        // child's edit itself, or one the merge resolves to the same
        // content. They are applied with no write of their own, and are
        // reported with the content both trees hold, so the caller's
        // record of the apply covers them and the copy can complete
        // instead of lingering on a path no apply ever answers.
        let mut noop: Vec<String> = asked
            .iter()
            .filter(|path| !write.iter().any(|entry| entry.path == **path))
            .map(|path| lossy(path))
            .collect();
        noop.sort();
        let mut noop_blobs: HashMap<String, ApplyBlobs> = HashMap::new();
        if !noop.is_empty() {
            let present = self.commit_blobs(shadow, &merged_tree, &noop).await;
            for path in &noop {
                let blob = present.get(path).cloned();
                let from = match &blob {
                    Some(_) => blob.clone(),
                    // A path neither tree has — the parent had already
                    // made the child's deletion. `Some` is what keeps the
                    // record from reading as a legacy one (see the
                    // engine's `write_stands`); no real oid is empty.
                    None => Some(String::new()),
                };
                noop_blobs.insert(
                    path.clone(),
                    ApplyBlobs {
                        written: blob,
                        from,
                    },
                );
            }
        }
        // The asked paths the workspace changes under while this apply
        // runs are named by the restore itself: it judges every path
        // against the side the merge read — the snapshot as it was taken,
        // which is also a path the apply owns was reset against — right
        // before it writes, not ten git calls before, so the window
        // between the check and the write is as small as the store can
        // make it. The paths of the write set that side never had are
        // named with it: anything sitting at one of them now is a change
        // under the apply the diff cannot see. The same listing says what
        // the workspace held at each written path before the apply — the
        // content a rewind would put back — which goes to the marker
        // beside what the apply wrote.
        let (judged_absent, side_blobs) = if write.is_empty() {
            (HashSet::new(), HashMap::new())
        } else {
            let names: Vec<String> = write.iter().map(|entry| lossy(&entry.path)).collect();
            let mut listing: Vec<&str> = vec!["ls-tree", "-z", snapshot_side.as_str(), "--"];
            listing.extend(names.iter().map(String::as_str));
            let present = match self.git_dir(shadow, &listing).await {
                Ok(out) => ls_tree_blobs(&out.stdout.text()),
                Err(reason) => return unavailable(reason),
            };
            let absent = write
                .iter()
                .map(|entry| entry.path.clone())
                .filter(|path| !present.contains_key(&lossy(path)))
                .collect::<HashSet<Vec<u8>>>();
            let sides = present
                .into_iter()
                .map(|(path, mode_oid)| {
                    let oid = mode_oid.split(' ').nth(1).unwrap_or_default().to_string();
                    (path, oid)
                })
                .collect::<HashMap<String, String>>();
            (absent, sides)
        };
        if write.is_empty() {
            // The workspace already holds the merge's answer for every
            // asked path: the no-op paths above are the whole answer.
            return ApplyOutcome::Applied {
                restored: noop,
                removed: Vec::new(),
                skipped: Vec::new(),
                during: Vec::new(),
                blobs: noop_blobs,
            };
        }
        // The tree the restore goes to: the parent's own snapshot with the
        // asked paths taken from the merge, so the restore touches those
        // paths and no other. Built through a scratch index, which leaves
        // the shadow's own index the state the restore diffs against.
        let listed = match self
            .git_dir(shadow, &["ls-tree", "-r", "-z", &merged_tree])
            .await
        {
            Ok(out) => out.stdout.text(),
            Err(reason) => return unavailable(reason),
        };
        let mut merged_entries: HashMap<Vec<u8>, String> = HashMap::new();
        for entry in listed.split('\0') {
            let Some((meta, path)) = entry.split_once('\t') else {
                continue;
            };
            let mut fields = meta.split(' ');
            let (Some(mode), kind, Some(oid)) = (fields.next(), fields.next(), fields.next())
            else {
                continue;
            };
            if kind.is_none_or(|kind| kind != "blob") {
                continue;
            }
            merged_entries.insert(path.as_bytes().to_vec(), format!("{mode} {oid}"));
        }
        // `"<mode> <oid> <stage>\t<path>"`, NUL apart, read by
        // `update-index --index-info`: a zero mode and oid removes the
        // path. A gitlink of the merged tree is never one of ours to write.
        let mut info = Vec::new();
        let mut took = 0usize;
        for entry in &write {
            match merged_entries.get(&entry.path) {
                Some(mode_oid) if !mode_oid.starts_with("160000 ") => {
                    info.extend_from_slice(mode_oid.as_bytes());
                    info.extend_from_slice(b" 0\t");
                    info.extend_from_slice(&entry.path);
                    info.push(0);
                    took += 1;
                }
                // The merge does not have the path: it removes it.
                None if entry.status == b'D' => {
                    info.extend_from_slice(b"0 0000000000000000000000000000000000000000 0\t");
                    info.extend_from_slice(&entry.path);
                    info.push(0);
                    took += 1;
                }
                _ => {}
            }
        }
        let target = if took == 0 {
            plain.clone()
        } else {
            let index = shadow.join(format!("index-apply-{session_id}"));
            let _ = std::fs::remove_file(&index);
            let built = async {
                self.git_scratch_index(shadow, &canonical, &["read-tree", &plain], &index, None)
                    .await?;
                self.git_scratch_index(
                    shadow,
                    &canonical,
                    &["update-index", "-z", "--index-info"],
                    &index,
                    Some(&info),
                )
                .await?;
                self.git_scratch_index(shadow, &canonical, &["write-tree"], &index, None)
                    .await
            }
            .await;
            let _ = std::fs::remove_file(&index);
            match built {
                Ok(out) => out.stdout.text().trim().to_string(),
                Err(reason) => return unavailable(format!("building the merged tree: {reason}")),
            }
        };
        if target.len() != 40 {
            return unavailable(format!("git write-tree said {target:?}"));
        }
        // The restore reads the tree's exclude record: the merged tree
        // holds what the parent's snapshot holds, minus nothing.
        if let Err(reason) =
            self.write_excludes_of(shadow, &target, &Self::excludes_of(shadow, &plain))
        {
            return unavailable(reason);
        }
        // The state right before the apply, for `/redo`: the tree the merge
        // judged, taken above onto the session's chain.
        Self::push_redo(
            shadow,
            session_id,
            RedoEntry {
                tree: plain,
                turns: Self::turns_of(shadow),
            },
        );
        // The restore touches the asked paths it is writing and no other,
        // so a file the workspace gained or changed while this apply ran —
        // which the target tree knows nothing of — keeps its live state.
        let only: HashSet<Vec<u8>> = write.iter().map(|entry| entry.path.clone()).collect();
        match Box::pin(self.restore_chain(RestoreCall {
            session_id,
            workspace: &canonical,
            shadow,
            options,
            target: &target,
            push_current: false,
            only: Some(&only),
            judged: Some((snapshot_side.as_str(), &judged_absent)),
        }))
        .await
        {
            RestoreOutcome::Restored(report) => {
                // The paths the restore refused as changed under the apply
                // come back as its own reason, and are the apply's
                // conflicts, not its refusals.
                let mut during = Vec::new();
                let mut skipped = Vec::new();
                for pair in report.skipped {
                    if pair.1 == CHANGED_DURING_APPLY {
                        during.push(pair.0);
                    } else {
                        skipped.push(pair);
                    }
                }
                // The blob of the merged tree at each path the restore
                // wrote or removed — what the apply left in the workspace
                // — beside the blob the workspace held there before, for
                // the marker to remember next to the copy's blob.
                let mut blobs = HashMap::new();
                for path in report.restored.iter().chain(&report.removed) {
                    blobs.insert(
                        path.clone(),
                        ApplyBlobs {
                            written: merged_entries
                                .get(path.as_bytes())
                                .and_then(|mode_oid| mode_oid.split(' ').nth(1))
                                .map(str::to_string),
                            from: side_blobs.get(path).cloned(),
                        },
                    );
                }
                blobs.extend(noop_blobs);
                let mut restored = report.restored;
                restored.extend(noop);
                ApplyOutcome::Applied {
                    restored,
                    removed: report.removed,
                    skipped,
                    during,
                    blobs,
                }
            }
            RestoreOutcome::Unavailable(reason) => unavailable(reason),
        }
    }

    /// The shared body of a restore: the careful walk of what differs from
    /// the call's `target`. `RestoreCall::push_current` says whether the
    /// state right before the restore is taken and pushed onto the
    /// session's redo stack (a rewind's restore) or not (a redo, which
    /// pops instead: `redo` calls this with the stack's top and consumes
    /// it on success). `RestoreCall::only`, when set, is the whole world
    /// the restore may touch: an apply passes its asked paths, so a file
    /// the workspace gained or changed while the apply ran — which the
    /// target tree knows nothing of — is not written back to it.
    async fn restore_chain(&self, call: RestoreCall<'_>) -> RestoreOutcome {
        let RestoreCall {
            session_id,
            workspace,
            shadow,
            options,
            target,
            push_current,
            only,
            judged,
        } = call;
        sweep_journaled_leftovers(&self.root);
        let excludes = options.excludes();
        let then = Self::excludes_of(shadow, target);
        // The state before the restore, so the restore can be undone. The
        // entry carries the turn count as it stands now: any attempt counted
        // after this lands after the restore, and a later redo of this entry
        // refuses.
        if push_current {
            match self
                .add_and_extend_tree(session_id, shadow, workspace, SUBJECT_CURRENT, &excludes)
                .await
            {
                Ok(tree) => Self::push_redo(
                    shadow,
                    session_id,
                    RedoEntry {
                        tree,
                        turns: Self::turns_of(shadow),
                    },
                ),
                Err(reason) => {
                    Self::clear_index_lock(shadow);
                    return RestoreOutcome::Unavailable(reason);
                }
            }
        }
        // The paths the pre-restore snapshot holds. A directory in the way
        // of a file the tree has may only be replaced when everything under
        // it is one of these: git's checkout removes whatever sits there.
        let indexed: HashSet<Vec<u8>> =
            match self.git(shadow, workspace, &["ls-files", "-z"], None).await {
                Ok(out) => out
                    .stdout
                    .bytes
                    .split(|b| *b == 0)
                    .filter(|path| !path.is_empty())
                    .map(|path| path.to_vec())
                    .collect(),
                Err(reason) => return RestoreOutcome::Unavailable(reason),
            };
        // What differs between the target tree and the work tree, which the
        // add above just made whole in the index.
        let diff = match self
            .git(
                shadow,
                workspace,
                &["diff", "--no-renames", "--name-status", "-z", target],
                None,
            )
            .await
        {
            Ok(out) => out,
            Err(reason) => return RestoreOutcome::Unavailable(reason),
        };
        let mut entries = parse_name_status(&diff.stdout.bytes);
        if let Some(only) = only {
            entries.retain(|entry| only.contains(&entry.path));
        }
        // A path under a symlinked or plain-file parent is sorted out
        // before git is asked anything about it: `check-ignore` dies on
        // such a path ("beyond a symbolic link"), and one of them took the
        // whole restore with it. They are held back for the second pass
        // below — the removal pass may take the parent away, and what then
        // sits under plain directories comes back — and everything else is
        // restored now.
        let mut beyond_entries: Vec<DiffEntry> = entries
            .iter()
            .filter(|entry| !under_plain_dirs(workspace, &entry.path))
            .cloned()
            .collect();
        let beyond: HashSet<Vec<u8>> = beyond_entries
            .iter()
            .map(|entry| entry.path.clone())
            .collect();
        let paths: Vec<Vec<u8>> = entries
            .iter()
            .map(|entry| entry.path.clone())
            .filter(|path| !beyond.contains(path))
            .collect();
        // The rules of the workspace as it is now: the shadow's own
        // excludes and the workspace's `.gitignore` files, and the rules of
        // the user's repository around the workspace, read-only. A path any
        // of them matches is not the restore's to touch.
        let mut ignored_now = match self.ignored_paths(shadow, workspace, &paths).await {
            Ok(set) => set,
            Err(reason) => return RestoreOutcome::Unavailable(reason),
        };
        // The user's repository can be unreadable (another owner, a
        // timeout): the restore goes on, but no path is then removed that
        // is not provably un-ignored.
        let mut user_rules_unreadable = false;
        match self.user_ignored(workspace, &paths).await {
            Ok(set) => ignored_now.extend(set),
            Err(_) => user_rules_unreadable = true,
        }
        // A path the target tree does not have may have been ignored when
        // the tree was taken, and so never snapshotted: it is not the
        // restore's to remove. Only the removal candidates need this.
        let removals: Vec<Vec<u8>> = entries
            .iter()
            .filter(|entry| matches!(entry.status, b'A' | b'C'))
            .map(|entry| entry.path.clone())
            .filter(|path| !beyond.contains(path))
            .collect();
        let ignored_then =
            match Box::pin(self.ignored_at_tree(shadow, workspace, target, &then, &removals)).await
            {
                Ok(set) => set,
                Err(reason) => return RestoreOutcome::Unavailable(reason),
            };
        let mut report = RestoreReport::default();
        let mut write_back: Vec<Vec<u8>> = Vec::new();
        let mut to_remove: Vec<Vec<u8>> = Vec::new();
        for entry in &entries {
            let path = entry.path.clone();
            if beyond.contains(&path) {
                // Its turn comes after the removal pass.
                continue;
            }
            if ignored_now.contains(&path) {
                report.skipped.push((lossy(&path), "ignored now".into()));
            } else if matches!(entry.status, b'A' | b'C')
                && (user_rules_unreadable || ignored_then.contains(&path))
            {
                let reason = if user_rules_unreadable {
                    "the enclosing repository's ignore rules could not be read"
                } else {
                    "ignored when the snapshot was taken"
                };
                report.skipped.push((lossy(&path), reason.into()));
            } else {
                match entry.status {
                    // The tree's copy differs from what is there now, or is
                    // gone: write it back.
                    b'M' | b'D' | b'T' => {
                        if dir_holds_unsnapshotted(workspace, &path, &indexed).await {
                            report.skipped.push((
                                lossy(&path),
                                "the directory holds files no snapshot has".into(),
                            ));
                        } else {
                            write_back.push(path);
                        }
                    }
                    // There now, not in the tree: remove it.
                    b'A' | b'C' => to_remove.push(path),
                    other => report
                        .skipped
                        .push((lossy(&path), format!("the diff said {}", other as char))),
                }
            }
        }
        // The workspace root, the one directory every write and removal
        // below starts from: each goes down to its file one component at a
        // time, never through a symlink (`at`).
        let root = match at::Dir::open(workspace) {
            Ok(root) => root,
            Err(e) => {
                return RestoreOutcome::Unavailable(format!(
                    "opening {}: {e}",
                    workspace.display()
                ));
            }
        };
        // An apply's paths are judged against the side its merge read the
        // workspace as, one last time, here where only this restore's own
        // writes stand between the check and the file: a path the
        // workspace changed under the apply is not the apply's to write
        // or remove, so it is named and nothing of it runs. The state of
        // each path is noted before that check, and every write and
        // removal compares it again at its very last step: a change after
        // the check is caught there too.
        let mut expect: Option<HashMap<Vec<u8>, Option<at::StatId>>> = None;
        if let Some((judged, absent)) = judged {
            let mut check: Vec<Vec<u8>> = write_back
                .iter()
                .chain(&to_remove)
                .cloned()
                .chain(beyond_entries.iter().map(|entry| entry.path.clone()))
                .collect();
            check.sort_unstable();
            check.dedup();
            let states: HashMap<Vec<u8>, Option<at::StatId>> = check
                .iter()
                .map(|path| (path.clone(), at::state_of(&root, path).ok().flatten()))
                .collect();
            let changed = match self
                .paths_changed_since(shadow, workspace, judged, &check, absent)
                .await
            {
                Ok(changed) => changed,
                Err(reason) => return RestoreOutcome::Unavailable(reason),
            };
            if !changed.is_empty() {
                let flagged: HashSet<String> = changed.iter().cloned().collect();
                write_back.retain(|path| !flagged.contains(&lossy(path)));
                to_remove.retain(|path| !flagged.contains(&lossy(path)));
                beyond_entries.retain(|entry| !flagged.contains(&lossy(&entry.path)));
                for path in &changed {
                    report
                        .skipped
                        .push((path.clone(), CHANGED_DURING_APPLY.into()));
                }
            }
            expect = Some(states);
        }
        // Removals run before any write. A write can put a symlink where a
        // directory stood, and a removal after it would resolve `d/x`
        // through the new link and unlink a file outside the workspace:
        // removals first is the order that cannot, and each removal opens
        // its parents itself, refusing a symlink among them. The order
        // carries a case-only rename too (`readme.md` to `README.md`: the
        // old name removed, the new one written): on a case-insensitive
        // filesystem the two names are one file, so writing first and
        // removing after would unlink the file just written — never
        // re-order these two passes.
        // Off the runtime's worker threads: a large restore is tens of
        // thousands of file system calls.
        let root = Arc::new(root);
        let expect = Arc::new(expect);
        // The restore is about to write the workspace: the journal entry
        // taken out here is what tells a later sweep which workspace a
        // restore that died mid-write was writing. Every path out of this
        // call drops it, so only a crash leaves it behind.
        let _journaled = RestoreJournal::begin(&self.root, workspace);
        let removals = tokio::task::spawn_blocking({
            let (root, expect, mut hook) = (root.clone(), expect.clone(), self.take_hook());
            move || {
                let mut touched = Touched::new();
                let mut outcomes = Vec::with_capacity(to_remove.len());
                for path in to_remove {
                    run_hook(&mut hook, &path);
                    let outcome = remove_at(&root, &path, (*expect).as_ref(), &mut touched);
                    outcomes.push((path, outcome));
                }
                (outcomes, touched, hook)
            }
        });
        let (outcomes, mut touched, hook) = match removals.await {
            Ok(done) => done,
            Err(e) => return RestoreOutcome::Unavailable(format!("the removals stopped: {e}")),
        };
        self.put_hook(hook);
        let mut removed = Vec::new();
        for (path, outcome) in outcomes {
            match outcome {
                Ok(true) => removed.push(lossy(&path)),
                // Already gone: not a removal of the restore's.
                Ok(false) => {}
                Err(reason) => report.skipped.push((lossy(&path), reason)),
            }
        }
        report.removed = removed;
        let indexed = Arc::new(indexed);
        let writer = Arc::new(Writer {
            root,
            expect,
            indexed: indexed.clone(),
            removed_note: removed_note(&report.removed, push_current || judged.is_some()),
        });
        let mut failed = false;
        if !write_back.is_empty() {
            failed |= self
                .write_paths(
                    shadow,
                    workspace,
                    session_id,
                    target,
                    &writer,
                    &write_back,
                    &mut report,
                    &mut touched,
                )
                .await;
        }
        // The held-back paths, decided now that the removals have happened:
        // the symlink or plain file that stood in a parent's way may be one
        // of them, and what now sits under plain (or missing, which the
        // write makes) directories can be written back after all. The same
        // ignore rules apply, judged here because `check-ignore` cannot
        // take a path that crosses a symlink. Without this pass a symlinked
        // parent would leave the workspace holding neither the link nor
        // the tree's files under it.
        let reachable: HashSet<Vec<u8>> = beyond_entries
            .iter()
            .filter(|entry| {
                matches!(entry.status, b'M' | b'D' | b'T')
                    && under_plain_dirs(workspace, &entry.path)
            })
            .map(|entry| entry.path.clone())
            .collect();
        let mut ignored_second = HashSet::new();
        if !reachable.is_empty() {
            let paths: Vec<Vec<u8>> = reachable.iter().cloned().collect();
            ignored_second = match self.ignored_paths(shadow, workspace, &paths).await {
                Ok(set) => set,
                Err(reason) => return RestoreOutcome::Unavailable(reason),
            };
            // The user's repository unreadable is the first pass's business
            // for removals only; these are all write-backs, judged the same
            // way the first pass judges its own.
            if let Ok(set) = self.user_ignored(workspace, &paths).await {
                ignored_second.extend(set);
            }
        }
        let mut second: Vec<Vec<u8>> = Vec::new();
        for entry in &beyond_entries {
            let path = entry.path.clone();
            if !reachable.contains(&path) {
                report.skipped.push((lossy(&path), PARENT_NOT_PLAIN.into()));
            } else if ignored_second.contains(&path) {
                report.skipped.push((lossy(&path), "ignored now".into()));
            } else if dir_holds_unsnapshotted(workspace, &path, &indexed).await {
                report.skipped.push((
                    lossy(&path),
                    "the directory holds files no snapshot has".into(),
                ));
            } else {
                second.push(path);
            }
        }
        if !second.is_empty() {
            failed |= self
                .write_paths(
                    shadow,
                    workspace,
                    session_id,
                    target,
                    &writer,
                    &second,
                    &mut report,
                    &mut touched,
                )
                .await;
        }
        // Every file system the restore changed is flushed once more, after
        // its last rename and removal: a restore is reported done only once
        // the disk holds it. A flush that fails leaves the changes in the
        // page cache and nowhere safer, which the report says.
        let flushed = tokio::task::spawn_blocking(move || sync_all(&touched)).await;
        let flush_failed = match flushed {
            Ok(Ok(())) => None,
            Ok(Err(e)) => Some(e.to_string()),
            Err(e) => Some(e.to_string()),
        };
        if let Some(why) = flush_failed {
            failed = true;
            let reason = format!("changed, but flushing it to disk failed: {why}");
            for path in report.restored.drain(..).chain(report.removed.drain(..)) {
                report.skipped.push((path, reason.clone()));
            }
        }
        if failed {
            // Keep the chain honest about the half-restored state.
            let _ = self
                .add_and_extend(session_id, shadow, workspace, SUBJECT_RESTORED, &excludes)
                .await;
            Self::clear_index_lock(shadow);
            return RestoreOutcome::Restored(report);
        }
        // The index now matches the restored work tree, and the tree is the
        // chain's head, so the counts a picker shows stay true.
        if self
            .git(shadow, workspace, &["read-tree", target], None)
            .await
            .is_err()
        {
            // Exotic, but the files are back: re-stage what is really there
            // rather than claiming the tree is whole.
            let _ = self
                .add_and_extend(session_id, shadow, workspace, SUBJECT_RESTORED, &excludes)
                .await;
            Self::clear_index_lock(shadow);
            return RestoreOutcome::Restored(report);
        }
        if let Err(reason) = self
            .extend(session_id, shadow, workspace, target, SUBJECT_RESTORED)
            .await
        {
            return RestoreOutcome::Unavailable(reason);
        }
        self.collect_later(shadow);
        RestoreOutcome::Restored(report)
    }

    /// Stage `paths` of `target` in a directory of the shadow's own, as
    /// git's `checkout-index` writes them: the workspace's filters and eol
    /// rules applied, the exec bit set, a symlink as a link. What a restore
    /// writes is copied from there into the workspace (see
    /// [`Snapshots::write_paths`]), so git never writes the workspace
    /// itself. The paths go by stdin, NUL apart, literally.
    async fn stage(
        &self,
        shadow: &Path,
        workspace: &Path,
        session_id: &str,
        target: &str,
        paths: &[Vec<u8>],
    ) -> Result<PathBuf, String> {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let stage = shadow.join(format!("restore-stage-{session_id}-{n}"));
        let index = shadow.join(format!("index-stage-{session_id}-{n}"));
        let _ = std::fs::remove_dir_all(&stage);
        let _ = std::fs::remove_file(&index);
        std::fs::create_dir_all(&stage).map_err(|e| format!("{}: {e}", stage.display()))?;
        let prefix = format!("--prefix={}/", stage.to_string_lossy());
        let staged = async {
            self.git_scratch_index(shadow, workspace, &["read-tree", target], &index, None)
                .await?;
            self.git_scratch_index(
                shadow,
                workspace,
                &["checkout-index", prefix.as_str(), "-z", "--stdin"],
                &index,
                Some(&nul_joined(paths)),
            )
            .await
        }
        .await;
        let _ = std::fs::remove_file(&index);
        match staged {
            Ok(_) => Ok(stage),
            Err(reason) => {
                let _ = std::fs::remove_dir_all(&stage);
                Err(reason)
            }
        }
    }

    /// Write `paths` of `target` back into the workspace, the one way a
    /// restore writes files: each staged by git ([`Snapshots::stage`]),
    /// then, off the runtime's worker threads, written in two phases
    /// ([`Writer::write_all`]): every new file beside its destination, one
    /// flush per file system, then each renamed over its destination after
    /// a last look at it. Each path lands in the report as restored or
    /// skipped with why; the answer says whether any write failed
    /// outright. `touched` gathers the file systems written, for the
    /// restore's last flush.
    #[allow(clippy::too_many_arguments)]
    async fn write_paths(
        &self,
        shadow: &Path,
        workspace: &Path,
        session_id: &str,
        target: &str,
        writer: &Arc<Writer>,
        paths: &[Vec<u8>],
        report: &mut RestoreReport,
        touched: &mut Touched,
    ) -> bool {
        let stage = match self
            .stage(shadow, workspace, session_id, target, paths)
            .await
        {
            Ok(stage) => stage,
            Err(reason) => {
                for path in paths {
                    report.skipped.push((
                        lossy(path),
                        format!("not restored: {reason}{}", writer.removed_note),
                    ));
                }
                return true;
            }
        };
        let written = tokio::task::spawn_blocking({
            let (writer, stage, paths) = (writer.clone(), stage.clone(), paths.to_vec());
            let (mut seen, mut hook) = (std::mem::take(touched), self.take_hook());
            move || {
                let outcomes = writer.write_all(&stage, &paths, &mut seen, &mut hook);
                (outcomes, seen, hook)
            }
        })
        .await;
        let _ = std::fs::remove_dir_all(&stage);
        let outcomes = match written {
            Ok((outcomes, seen, hook)) => {
                *touched = seen;
                self.put_hook(hook);
                outcomes
            }
            Err(e) => paths
                .iter()
                .map(|path| (path.clone(), Err(Refused::Failed(e.to_string()))))
                .collect(),
        };
        let mut failed = false;
        for (path, outcome) in outcomes {
            match outcome {
                Ok(()) => report.restored.push(lossy(&path)),
                Err(Refused::Skipped(reason)) => report.skipped.push((lossy(&path), reason)),
                Err(Refused::Failed(reason)) => {
                    failed = true;
                    report.skipped.push((
                        lossy(&path),
                        format!("not restored: {reason}{}", writer.removed_note),
                    ));
                }
            }
        }
        failed
    }

    /// The test hook, taken out for a pass that runs off the runtime and
    /// put back after ([`Snapshots::put_hook`]).
    fn take_hook(&self) -> Hook {
        #[cfg(test)]
        {
            self.before_change
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
        }
    }

    /// Put back the hook [`Snapshots::take_hook`] took.
    fn put_hook(&self, hook: Hook) {
        #[cfg(test)]
        {
            *self.before_change.lock().unwrap_or_else(|e| e.into_inner()) = hook;
        }
        #[cfg(not(test))]
        let () = hook;
    }

    /// The blob oids the workspace holds at `paths`, as git itself would
    /// name them: a regular file by its content as `git add` would clean
    /// it for that path — the workspace's `.gitattributes` text, eol and
    /// filter rules applied, the way the snapshot that recorded the apply
    /// hashed it — a symlink by its link text, never filtered, and a
    /// missing path (or a directory) by its absence. What an apply wrote
    /// and the workspace still holds is judged by this, so a rewind that
    /// took the write away makes the path one to take again, and a file
    /// git checks out with CRLF still matches the LF blob it came from.
    pub async fn workspace_blobs(
        &self,
        shadow: &Path,
        workspace: &Path,
        paths: &[String],
    ) -> HashMap<String, String> {
        let mut blobs = HashMap::new();
        for path in paths {
            let full = workspace.join(path);
            let Ok(meta) = std::fs::symlink_metadata(&full) else {
                continue;
            };
            let (content, how) = if meta.is_symlink() {
                let Ok(target) = std::fs::read_link(&full) else {
                    continue;
                };
                (
                    target.as_os_str().as_bytes().to_vec(),
                    "--no-filters".to_string(),
                )
            } else if meta.is_file() {
                let Ok(content) = std::fs::read(&full) else {
                    continue;
                };
                (content, format!("--path={path}"))
            } else {
                continue;
            };
            if let Ok(out) = self
                .git(
                    shadow,
                    workspace,
                    &["hash-object", how.as_str(), "--stdin"],
                    Some(&content),
                )
                .await
            {
                blobs.insert(path.clone(), out.stdout.text().trim().to_string());
            }
        }
        blobs
    }

    /// The blob oids a commit holds at `paths`, absent from the map when
    /// the commit has none there: what an apply records for a path the
    /// workspace already held the merge's answer for.
    pub async fn commit_blobs(
        &self,
        shadow: &Path,
        commit: &str,
        paths: &[String],
    ) -> HashMap<String, String> {
        if paths.is_empty() {
            return HashMap::new();
        }
        let mut listing: Vec<&str> = vec!["ls-tree", "-z", commit, "--"];
        listing.extend(paths.iter().map(String::as_str));
        let Ok(out) = self.git_dir(shadow, &listing).await else {
            return HashMap::new();
        };
        ls_tree_blobs(&out.stdout.text())
            .into_iter()
            .map(|(path, mode_oid)| {
                let oid = mode_oid.split(' ').nth(1).unwrap_or_default().to_string();
                (path, oid)
            })
            .collect()
    }

    /// The paths among `paths` the workspace changed under since `tree`:
    /// a live state that differs from the tree a merge judged is not an
    /// apply's to write over. Called under the shadow's serial lock, from
    /// the restore itself, right before it writes or removes. A path the
    /// tree never had (`absent`) is invisible to the diff (an untracked
    /// file), so anything sitting at one now is a change under it all the
    /// same.
    async fn paths_changed_since(
        &self,
        shadow: &Path,
        workspace: &Path,
        tree: &str,
        paths: &[Vec<u8>],
        absent: &HashSet<Vec<u8>>,
    ) -> Result<Vec<String>, String> {
        let differing: HashSet<Vec<u8>> = match self
            .git(
                shadow,
                workspace,
                &["diff", "--no-renames", "--name-only", "-z", tree],
                None,
            )
            .await
        {
            Ok(out) => out
                .stdout
                .bytes
                .split(|byte| *byte == 0)
                .filter(|path| !path.is_empty())
                .map(|path| path.to_vec())
                .collect(),
            Err(reason) => return Err(reason),
        };
        Ok(paths
            .iter()
            .filter(|&path| {
                differing.contains(path)
                    || (absent.contains(path)
                        // Existence-only on purpose, so it also takes a
                        // directory standing where the merge's answer is
                        // a file or a symlink — the child removed `d/a`
                        // and `d/b` and made `d` a file: `d` is absent
                        // from the judged side and the workspace holds
                        // the directory, so it answers changed-during,
                        // the removals under it still run, `d` itself is
                        // never written and every retry answers the same.
                        // Not relaxed: this arm is what keeps an apply
                        // from writing over — or, before removals ran
                        // first, unlinking through — a live state the
                        // merge never judged. The way out is to remove
                        // the directory in the workspace first.
                        && workspace
                            .join(OsStr::from_bytes(path))
                            .symlink_metadata()
                            .is_ok())
            })
            .map(|path| lossy(path))
            .collect())
    }

    /// One `git check-ignore` for every path the diff named, against the
    /// rules of the workspace as it is now. `--no-index`: a path the index
    /// holds (the snapshot staged it before the rule appeared) is judged by
    /// the rule all the same. Exit 1, no path ignored, is an answer here,
    /// not a failure.
    async fn ignored_paths(
        &self,
        shadow: &Path,
        workspace: &Path,
        paths: &[Vec<u8>],
    ) -> Result<HashSet<Vec<u8>>, String> {
        if paths.is_empty() {
            return Ok(HashSet::new());
        }
        let stdin = nul_joined(paths);
        let out = self
            .git_expect(
                shadow,
                workspace,
                &["check-ignore", "--no-index", "-z", "--stdin"],
                Some(&stdin),
                &[0, 1],
            )
            .await?;
        Ok(split_paths(&out.stdout.bytes).collect())
    }

    /// The paths of `paths` the ignore rules of the user's own repository
    /// match — the repository at the workspace, or at any directory above
    /// it: the parent's `.gitignore` files and the repo's
    /// `.git/info/exclude` apply to a workspace that sits inside one. The
    /// call names no git directory of ours and writes nothing: it runs in
    /// the workspace, with git's own locks turned off and the discovery
    /// stopped at `$HOME`, so a dotfiles repository there is not the
    /// enclosing repository of every workspace under it. Outside any
    /// repository git answers 128 and nothing is ignored. A repository of
    /// another owner stays unreadable — `safe.directory` is never widened,
    /// because it would trust a `.git` anyone planted — and an unreadable
    /// or failed check is the caller's to fail safe on: nothing is
    /// provably un-ignored.
    async fn user_ignored(
        &self,
        workspace: &Path,
        paths: &[Vec<u8>],
    ) -> Result<HashSet<Vec<u8>>, String> {
        if paths.is_empty() {
            return Ok(HashSet::new());
        }
        let stdin = nul_joined(paths);
        let args = vec![
            "check-ignore".to_string(),
            "--no-index".to_string(),
            "-z".to_string(),
            "--stdin".to_string(),
        ];
        let mut spec = git_spec(workspace, &args, &[])
            .timeout(GIT_TIMEOUT)
            .max_output_bytes(GIT_OUTPUT_CAP);
        spec.stdin = StdinSpec::Bytes(stdin);
        spec.env.set("GIT_OPTIONAL_LOCKS", "0");
        if let Some(home) = &self.home {
            spec.env.set(
                "GIT_CEILING_DIRECTORIES",
                home.to_string_lossy().into_owned(),
            );
        }
        match Box::pin(self.exec.capture(spec, None)).await {
            Ok(ExecOutcome::Completed(out)) if [0, 1].contains(&out.exit.code().unwrap_or(-1)) => {
                Ok(split_paths(&out.stdout.bytes).collect())
            }
            Ok(ExecOutcome::Completed(out)) if out.exit.code() == Some(128) => {
                let text = out.stderr.text();
                if text.contains("not a git repository") {
                    Ok(HashSet::new())
                } else {
                    Err(text)
                }
            }
            Ok(ExecOutcome::Completed(out)) => {
                let mut text = out.stderr.text();
                if text.is_empty() {
                    text = out.stdout.text();
                }
                Err(text)
            }
            Ok(_) => Err("timed out".to_string()),
            Err(e) => Err(e.to_string()),
        }
    }

    /// The paths of `paths` the ignore rules of `tree` matched, as the
    /// workspace's own `.gitignore` files said when the tree was taken,
    /// plus the exclude list the tree was taken under. A path ignored then
    /// was never in a snapshot, so a restore must not remove it now that
    /// the rule is gone: the tree's `.gitignore` files are written into a
    /// scratch worktree and the stored excludes into a throwaway repo's
    /// `info/exclude`, and git judges there with no other rules.
    async fn ignored_at_tree(
        &self,
        shadow: &Path,
        workspace: &Path,
        tree: &str,
        then: &[String],
        paths: &[Vec<u8>],
    ) -> Result<HashSet<Vec<u8>>, String> {
        if paths.is_empty() {
            return Ok(HashSet::new());
        }
        // The tree's `.gitignore` files, by object id, so no path of the
        // tree ever needs the argument vector.
        let listed = self
            .git(shadow, workspace, &["ls-tree", "-r", "-z", tree], None)
            .await?;
        let rules: Vec<(String, Vec<u8>)> = listed
            .stdout
            .bytes
            .split(|b| *b == 0)
            .filter(|entry| !entry.is_empty())
            .filter_map(|entry| {
                let tab = entry.iter().position(|b| *b == b'\t')?;
                let (meta, path) = (&entry[..tab], &entry[tab + 1..]);
                let oid = meta.rsplit(|b| *b == b' ').next()?;
                if (path == b".gitignore" || path.ends_with(b"/.gitignore")) && oid.len() == 40 {
                    Some((String::from_utf8_lossy(oid).into_owned(), path.to_vec()))
                } else {
                    None
                }
            })
            .collect();
        if rules.is_empty() && then.is_empty() {
            return Ok(HashSet::new());
        }
        // The scratch worktree and the throwaway repo both live in the
        // shadow repo's own directory, which the workspace cannot reach,
        // and are removed at the end.
        let scratch = shadow.join("rb-check");
        let judge_repo = shadow.join("rb-then");
        let _ = std::fs::remove_dir_all(&scratch);
        let _ = std::fs::remove_dir_all(&judge_repo);
        std::fs::create_dir_all(&scratch).map_err(|e| format!("scratch: {e}"))?;
        for (oid, rule) in &rules {
            let content = self
                .git(shadow, workspace, &["cat-file", "blob", oid], None)
                .await?
                .stdout
                .bytes;
            let full = scratch.join(Path::new(OsStr::from_bytes(rule)));
            if let Some(parent) = full.parent() {
                std::fs::create_dir_all(parent).map_err(|e| format!("scratch: {e}"))?;
            }
            std::fs::write(&full, content).map_err(|e| format!("scratch: {e}"))?;
        }
        let init = vec![
            "init".to_string(),
            "--quiet".to_string(),
            "--bare".to_string(),
            judge_repo.to_string_lossy().into_owned(),
        ];
        let setup = async {
            self.run(git_spec(&scratch, &init, &self.blanked)).await?;
            std::fs::create_dir_all(judge_repo.join("info"))
                .map_err(|e| format!("scratch repo: {e}"))?;
            let mut text = String::new();
            for pattern in then {
                if pattern.contains('\n') || pattern.contains('\0') {
                    continue;
                }
                text.push_str(pattern);
                text.push('\n');
            }
            std::fs::write(judge_repo.join("info").join("exclude"), text)
                .map_err(|e| format!("scratch repo: {e}"))
        };
        let judged = match setup.await {
            Err(reason) => {
                let _ = std::fs::remove_dir_all(&scratch);
                let _ = std::fs::remove_dir_all(&judge_repo);
                return Err(reason);
            }
            Ok(()) => self.judge_in(&judge_repo, &scratch, paths).await,
        };
        let _ = std::fs::remove_dir_all(&scratch);
        let _ = std::fs::remove_dir_all(&judge_repo);
        judged
    }

    /// `git check-ignore` with `scratch` for a work tree and `judge_repo`
    /// for a git directory, so the `.gitignore` files written there and the
    /// repo's `info/exclude` are the rules that judge, and nothing else:
    /// no excludes file of the user's applies.
    async fn judge_in(
        &self,
        judge_repo: &Path,
        scratch: &Path,
        paths: &[Vec<u8>],
    ) -> Result<HashSet<Vec<u8>>, String> {
        let stdin = nul_joined(paths);
        let mut args = vec![
            "--git-dir".to_string(),
            judge_repo.to_string_lossy().into_owned(),
            "--work-tree".to_string(),
            scratch.to_string_lossy().into_owned(),
            "-c".to_string(),
            "core.excludesFile=/dev/null".to_string(),
        ];
        args.extend(
            ["check-ignore", "--no-index", "-z", "--stdin"]
                .iter()
                .map(|arg| arg.to_string()),
        );
        let mut spec = git_spec(scratch, &args, &self.blanked).timeout(GIT_TIMEOUT);
        spec.stdin = StdinSpec::Bytes(stdin);
        let out = self
            .exec
            .capture(spec, None)
            .await
            .map_err(|e| e.to_string())?;
        match out {
            ExecOutcome::Completed(out) if [0, 1].contains(&out.exit.code().unwrap_or(-1)) => {
                Ok(split_paths(&out.stdout.bytes).collect())
            }
            ExecOutcome::Completed(out) => {
                let mut text = out.stderr.text();
                if text.is_empty() {
                    text = out.stdout.text();
                }
                Err(text)
            }
            _ => Err("timed out".to_string()),
        }
    }

    /// The session's snapshot chain, newest first, each keyed commit with
    /// how many files differ between its tree and the newest one. Commits
    /// without a turn key are not listed. `Empty` when the session has no
    /// chain; a refusal standing on the workspace is not this function's
    /// business (`refusal_of`), because the chain that exists stays
    /// usable whatever stands. Trees are only read, so the repo's serial
    /// lock is not taken and a background collection changes nothing.
    pub async fn chain_state(&self, session_id: &str, workspace: &Path) -> ChainState {
        let Ok(canonical) = std::fs::canonicalize(workspace) else {
            return ChainState::Empty;
        };
        let shadow = self.shadow_of(&canonical);
        if !shadow.join("objects").is_dir() {
            return ChainState::Empty;
        }
        let Ok(commits) = self.walk(session_id, &shadow, &canonical).await else {
            return ChainState::Empty;
        };
        let Some(top) = commits.first().map(|commit| commit.tree.clone()) else {
            return ChainState::Empty;
        };
        let mut memo: HashMap<String, u32> = HashMap::new();
        let mut entries = Vec::new();
        for commit in &commits {
            if SPECIAL_SUBJECTS.contains(&commit.subject.as_str()) {
                continue;
            }
            let changed = match memo.get(&commit.tree) {
                Some(count) => *count,
                None => {
                    let count = if commit.tree == top {
                        0
                    } else {
                        match self
                            .git(
                                &shadow,
                                &canonical,
                                &["diff", "--name-only", &commit.tree, &top],
                                None,
                            )
                            .await
                        {
                            Ok(out) => out
                                .stdout
                                .bytes
                                .split(|b| *b == b'\n')
                                .filter(|line| !line.is_empty())
                                .count() as u32,
                            Err(_) => return ChainState::Empty,
                        }
                    };
                    memo.insert(commit.tree.clone(), count);
                    count
                }
            };
            entries.push(ChainEntry {
                subject: commit.subject.clone(),
                files_changed: changed,
            });
        }
        ChainState::Chain(entries)
    }

    /// Drop the session's ref and its redo stack, so its trees go at the
    /// next collection. The session's own files are gone by the time this
    /// runs.
    pub async fn drop_session(&self, workspace: &Path, session_id: &str) {
        let Ok(canonical) = std::fs::canonicalize(workspace) else {
            return;
        };
        let shadow = self.shadow_of(&canonical);
        if !shadow.join("objects").is_dir() {
            return;
        }
        let _ = std::fs::remove_file(marker_of(&shadow, &format!("redo.{session_id}")));
        let reference = format!("refs/rb/{session_id}");
        let _ = self
            .git(&shadow, &canonical, &["update-ref", "-d", &reference], None)
            .await;
    }

    /// The chain's commits, newest first.
    async fn walk(
        &self,
        session_id: &str,
        shadow: &Path,
        workspace: &Path,
    ) -> Result<Vec<ChainCommit>, String> {
        let reference = format!("refs/rb/{session_id}");
        let listed = self
            .git(
                shadow,
                workspace,
                &["log", "--format=%H %T %s", &reference],
                None,
            )
            .await?;
        let mut commits = Vec::new();
        for line in listed.stdout.bytes.split(|b| *b == b'\n') {
            if line.is_empty() {
                continue;
            }
            let line = String::from_utf8_lossy(line);
            let mut parts = line.splitn(3, ' ');
            let (Some(_id), Some(tree), Some(subject)) = (parts.next(), parts.next(), parts.next())
            else {
                continue;
            };
            if tree.len() != 40 || subject.is_empty() {
                continue;
            }
            commits.push(ChainCommit {
                subject: subject.to_string(),
                tree: tree.to_string(),
            });
        }
        if commits.is_empty() {
            return Err("this session has no file snapshots".to_string());
        }
        Ok(commits)
    }

    /// `git gc` in the background when the repo is old enough to be worth
    /// it: after its first ten snapshots and its first hour, at most once a
    /// day. The marker is stamped first, so at most one collection is
    /// started. No lock is held: `gc` packs objects that every snapshot
    /// keeps reachable and prunes only what is older than its grace, so it
    /// cannot race a snapshot into losing a tree, and a turn never waits
    /// behind it.
    fn collect_later(&self, shadow: &Path) {
        let count = marker_u64(shadow, "count");
        if count < GC_AFTER_SNAPSHOTS {
            return;
        }
        let born = marker_u64(shadow, "born");
        let now = unix_now();
        if born == 0 || now.saturating_sub(born) < GC_AFTER_SECS {
            return;
        }
        let stale = std::fs::read_to_string(marker_of(shadow, "gc"))
            .ok()
            .and_then(|text| text.trim().parse::<u64>().ok())
            .is_none_or(|last| now.saturating_sub(last) > GC_EVERY_SECS);
        if !stale {
            return;
        }
        let _ = std::fs::create_dir_all(&self.root);
        let _ = std::fs::write(marker_of(shadow, "gc"), format!("{now}\n"));
        let exec = self.exec.clone();
        let shadow = shadow.to_path_buf();
        let blanked = self.blanked.clone();
        let task = tokio::spawn(async move {
            let args = vec![
                "--git-dir".to_string(),
                shadow.to_string_lossy().into_owned(),
                "-c".to_string(),
                "core.hooksPath=/dev/null".to_string(),
                "gc".to_string(),
                "--quiet".to_string(),
                "--prune=30.days".to_string(),
            ];
            let spec = git_spec(&shadow, &args, &blanked).timeout(GC_TIMEOUT);
            if let Err(e) = exec.capture(spec, None).await {
                tracing::warn!(error = %e, shadow = %shadow.display(), "snapshot gc failed");
            }
        });
        #[cfg(test)]
        self.collections
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(task);
        #[cfg(not(test))]
        drop(task);
    }

    /// Wait until every background collection this store started has
    /// finished, `git gc` and the processes it started included.
    #[cfg(test)]
    async fn finish_collections(&self) {
        let tasks =
            std::mem::take(&mut *self.collections.lock().unwrap_or_else(|e| e.into_inner()));
        for task in tasks {
            task.await.expect("the gc task panicked");
        }
    }

    /// One git call that names both directories, with the shadow repo's
    /// fixed settings on top of everything and no `GIT_*` of the daemon's
    /// own environment.
    async fn git(
        &self,
        shadow: &Path,
        workspace: &Path,
        args: &[&str],
        stdin: Option<&[u8]>,
    ) -> Result<Capture, String> {
        self.git_expect(shadow, workspace, args, stdin, &[0]).await
    }

    /// [`Snapshots::git`] for arguments the caller built itself.
    async fn git_owned(
        &self,
        shadow: &Path,
        workspace: &Path,
        args: &[String],
    ) -> Result<Capture, String> {
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        self.git_expect(shadow, workspace, &args, None, &[0]).await
    }

    async fn git_expect(
        &self,
        shadow: &Path,
        workspace: &Path,
        args: &[&str],
        stdin: Option<&[u8]>,
        exits: &[i32],
    ) -> Result<Capture, String> {
        let mut full = vec![
            "--git-dir".to_string(),
            shadow.to_string_lossy().into_owned(),
            "--work-tree".to_string(),
            workspace.to_string_lossy().into_owned(),
        ];
        full.extend(config_args());
        full.extend(args.iter().map(|arg| arg.to_string()));
        self.git_raw(workspace, &full, stdin, exits).await
    }

    /// One git call that names only the git dir, for the commands a work
    /// tree would only confuse: `worktree add`, the diffs between two
    /// trees, ref updates.
    async fn git_dir(&self, shadow: &Path, args: &[&str]) -> Result<Capture, String> {
        self.git_dir_expect(shadow, args, &[0]).await
    }

    /// [`Snapshots::git_dir`] that accepts the exit codes `exits`, for the
    /// one command that answers in its status: a `merge-tree` reports the
    /// conflicts it could not settle with exit 1.
    async fn git_dir_expect(
        &self,
        shadow: &Path,
        args: &[&str],
        exits: &[i32],
    ) -> Result<Capture, String> {
        let mut full = vec![
            "--git-dir".to_string(),
            shadow.to_string_lossy().into_owned(),
        ];
        full.extend(config_args());
        full.extend(args.iter().map(|arg| arg.to_string()));
        self.git_raw(Path::new("/"), &full, None, exits).await
    }

    /// The paths the repository at `workspace` tracks, `None` when the
    /// workspace is no repository. This is the one call that names the
    /// user's own git directory, so it is built the way the shadow's calls
    /// are built and more: the git dir and work tree are named (a bare
    /// discovery walk from the workspace would find an enclosing
    /// repository instead — `$HOME`'s dotfiles one included), the safety
    /// [`CONFIG`] comes ahead of the repository's own, so a
    /// `core.fsmonitor` hook or daemon of theirs cannot run, optional
    /// locks are off, and discovery is stopped at the workspace's parent
    /// besides. A repository git refuses to answer for (a dubious owner,
    /// a broken `.git`) reads as untracked: nothing is brought back.
    async fn tracked_files_of(&self, workspace: &Path) -> Option<String> {
        let git_dir = workspace.join(".git");
        if !git_dir.exists() {
            return None;
        }
        let mut full = vec![
            "--git-dir".to_string(),
            git_dir.to_string_lossy().into_owned(),
            "--work-tree".to_string(),
            workspace.to_string_lossy().into_owned(),
        ];
        full.extend(config_args());
        full.extend(["ls-files".to_string(), "-z".to_string()]);
        let mut spec = git_spec(workspace, &full, &self.blanked)
            .timeout(GIT_TIMEOUT)
            .max_output_bytes(GIT_OUTPUT_CAP);
        spec.env.set("GIT_OPTIONAL_LOCKS", "0");
        if let Some(parent) = workspace.parent() {
            spec.env.set(
                "GIT_CEILING_DIRECTORIES",
                parent.to_string_lossy().into_owned(),
            );
        }
        let out = match Box::pin(self.exec.capture(spec, None)).await {
            Ok(ExecOutcome::Completed(out))
                if [0, 128].contains(&out.exit.code().unwrap_or(-1)) =>
            {
                out
            }
            Ok(ExecOutcome::Completed(out)) => {
                let mut text = out.stderr.text();
                if text.is_empty() {
                    text = out.stdout.text();
                }
                tracing::warn!(
                    workspace = %workspace.display(),
                    "list its tracked files for the isolated copy: {text}"
                );
                return None;
            }
            Ok(_) => {
                tracing::warn!(
                    workspace = %workspace.display(),
                    "list its tracked files for the isolated copy: timed out"
                );
                return None;
            }
            Err(e) => {
                tracing::warn!(
                    workspace = %workspace.display(),
                    "list its tracked files for the isolated copy: {e}"
                );
                return None;
            }
        };
        if out.exit.success() {
            Some(out.stdout.text())
        } else {
            None
        }
    }

    async fn git_raw(
        &self,
        cwd: &Path,
        full: &[String],
        stdin: Option<&[u8]>,
        exits: &[i32],
    ) -> Result<Capture, String> {
        let mut spec = git_spec(cwd, full, &self.blanked)
            .timeout(GIT_TIMEOUT)
            .max_output_bytes(GIT_OUTPUT_CAP);
        if let Some(bytes) = stdin {
            spec.stdin = StdinSpec::Bytes(bytes.to_vec());
        }
        match Box::pin(self.exec.capture(spec, None)).await {
            Ok(ExecOutcome::Completed(out)) if exits.contains(&out.exit.code().unwrap_or(-1)) => {
                Ok(out)
            }
            Ok(ExecOutcome::Completed(out)) => {
                let mut text = out.stderr.text();
                if text.is_empty() {
                    text = out.stdout.text();
                }
                Err(text)
            }
            Ok(_) => Err("timed out".to_string()),
            Err(e) => Err(e.to_string()),
        }
    }

    /// One git call against a scratch index file, so the shadow's own index
    /// is never touched: [`Snapshots::tracked_complete_tree`] layers files
    /// onto a tree through one.
    async fn git_scratch_index(
        &self,
        shadow: &Path,
        workspace: &Path,
        args: &[&str],
        index: &Path,
        stdin: Option<&[u8]>,
    ) -> Result<Capture, String> {
        let mut full = vec![
            "--git-dir".to_string(),
            shadow.to_string_lossy().into_owned(),
            "--work-tree".to_string(),
            workspace.to_string_lossy().into_owned(),
        ];
        full.extend(config_args());
        full.extend(args.iter().map(|arg| arg.to_string()));
        let mut spec = git_spec(workspace, &full, &self.blanked)
            .timeout(GIT_TIMEOUT)
            .max_output_bytes(GIT_OUTPUT_CAP);
        spec.env
            .set("GIT_INDEX_FILE", index.to_string_lossy().into_owned());
        if let Some(bytes) = stdin {
            spec.stdin = StdinSpec::Bytes(bytes.to_vec());
        }
        match Box::pin(self.exec.capture(spec, None)).await {
            Ok(ExecOutcome::Completed(out)) if out.exit.success() => Ok(out),
            Ok(ExecOutcome::Completed(out)) => {
                let mut text = out.stderr.text();
                if text.is_empty() {
                    text = out.stdout.text();
                }
                Err(text)
            }
            Ok(_) => Err("timed out".to_string()),
            Err(e) => Err(e.to_string()),
        }
    }

    async fn run(&self, spec: ProcessSpec) -> Result<(), String> {
        match Box::pin(self.exec.capture(spec, None)).await {
            Ok(ExecOutcome::Completed(out)) if out.exit.success() => Ok(()),
            Ok(ExecOutcome::Completed(out)) => {
                let mut text = out.stderr.text();
                if text.is_empty() {
                    text = out.stdout.text();
                }
                Err(text)
            }
            Ok(_) => Err("timed out".to_string()),
            Err(e) => Err(e.to_string()),
        }
    }
}

/// One commit of a session's chain, as [`Snapshots::walk`] lists it.
struct ChainCommit {
    subject: String,
    tree: String,
}

/// The admin directory git keeps for the worktree at `dir` inside `shadow`:
/// `worktrees/<the name of dir>`. The engine names every worktree after
/// the child it belongs to, so the name is unique per shadow.
fn worktree_admin(shadow: &Path, dir: &Path) -> PathBuf {
    let name = dir
        .file_name()
        .map(|name| name.to_os_string())
        .unwrap_or_else(|| dir.as_os_str().to_os_string());
    shadow.join("worktrees").join(name)
}

/// The files under `root` as relative paths, sorted, `.git` directories
/// aside and symlinks never followed: what a walk of a nested repository's
/// directory in an isolated copy finds.
fn files_under(root: &Path) -> Vec<String> {
    fn walk(dir: &Path, prefix: &str, out: &mut Vec<String>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        let mut entries: Vec<_> = entries.flatten().collect();
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            let name = entry.file_name().to_string_lossy().into_owned();
            let rel = if prefix.is_empty() {
                name.clone()
            } else {
                format!("{prefix}/{name}")
            };
            let is_dir = entry.file_type().is_ok_and(|kind| kind.is_dir());
            if is_dir {
                if name == ".git" {
                    continue;
                }
                walk(&entry.path(), &rel, out);
            } else {
                out.push(rel);
            }
        }
    }
    let mut out = Vec::new();
    walk(root, "", &mut out);
    out
}

/// The settings every call into a shadow repo carries. `core.autocrlf`,
/// `core.hooksPath` and `commit.gpgsign` are the design's; the rest close
/// the paths a workspace's own files could take.
const CONFIG: &[(&str, &str)] = &[
    ("core.autocrlf", "false"),
    ("core.hooksPath", "/dev/null"),
    ("commit.gpgsign", "false"),
    // No attribute file of the user's, so a workspace `.gitattributes`
    // cannot name a filter their config defines: nothing runs on add.
    ("core.attributesFile", "/dev/null"),
    ("core.fsmonitor", "false"),
    ("log.showSignature", "false"),
    ("protocol.allow", "never"),
    ("gc.auto", "0"),
    // A nested repository in the workspace becomes a gitlink entry; the
    // diff must not enter it, and no summary may read its HEAD.
    ("diff.ignoreSubmodules", "all"),
    ("submodule.recurse", "false"),
    ("status.submoduleSummary", "false"),
    ("user.name", "rustbucket"),
    ("user.email", "snapshots@rustbucket.invalid"),
];

/// The `-c` pairs of [`CONFIG`], as leading git arguments.
fn config_args() -> Vec<String> {
    let mut args = Vec::with_capacity(CONFIG.len() * 2);
    for (key, value) in CONFIG {
        args.push("-c".to_string());
        args.push(format!("{key}={value}"));
    }
    args
}

/// A `git` process in `cwd` with `args`, its environment scrubbed of
/// everything git-specific the daemon's own environment carries and given
/// what a fixed author and a quiet run need. The programs the user's global
/// config names are blanked through `GIT_CONFIG_COUNT`, which outranks
/// every config file: the workspace's own `.git` config is never read,
/// because the git dir is always the shadow repo's.
fn git_spec(cwd: &Path, args: &[String], blanked: &[String]) -> ProcessSpec {
    let mut spec = ProcessSpec::new("git", cwd, ExecPurpose::Helper)
        .args(args.iter().cloned())
        .max_output_bytes(GIT_OUTPUT_CAP);
    scrub_git_env(&mut spec.env, blanked);
    spec
}

/// Take every `GIT_*` variable of the daemon's own environment away, so a
/// git the user exported nothing into and a git inside a repository of
/// theirs both behave the same, and set what a fixed author and a quiet run
/// need.
///
/// `blanked` names the user's global config keys whose programs must not
/// run (the snapshot repo never executes anything a config names). A
/// filter whose `clean`, `smudge` or `process` command is blanked also has
/// its `required` flag turned off: git-lfs installs `filter.lfs.required
/// = true` beside its commands, and a filter that is required and empty
/// makes every `git add` fail.
fn scrub_git_env(env: &mut EnvPolicy, blanked: &[String]) {
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("GIT_") {
            env.remove.push(name);
        }
    }
    env.set("GIT_AUTHOR_NAME", "rustbucket");
    env.set("GIT_AUTHOR_EMAIL", "snapshots@rustbucket.invalid");
    env.set("GIT_COMMITTER_NAME", "rustbucket");
    env.set("GIT_COMMITTER_EMAIL", "snapshots@rustbucket.invalid");
    env.set("GIT_CONFIG_NOSYSTEM", "1");
    env.set("GIT_TERMINAL_PROMPT", "0");
    env.set("GIT_ALLOW_PROTOCOL", "rb-none");
    env.set("GIT_NO_LAZY_FETCH", "1");
    env.set("LC_ALL", "C");
    let mut count = 0usize;
    for key in blanked {
        env.set(format!("GIT_CONFIG_KEY_{count}"), key.clone());
        env.set(format!("GIT_CONFIG_VALUE_{count}"), String::new());
        count += 1;
        if let Some((filter, what)) = key
            .strip_prefix("filter.")
            .and_then(|rest| rest.rsplit_once('.'))
            && matches!(what, "clean" | "smudge" | "process")
        {
            env.set(
                format!("GIT_CONFIG_KEY_{count}"),
                format!("filter.{filter}.required"),
            );
            env.set(format!("GIT_CONFIG_VALUE_{count}"), "false");
            count += 1;
        }
    }
    env.set("GIT_CONFIG_COUNT", count.to_string());
}

/// The marker file of `kind` beside the shadow repo at `shadow`:
/// `<hash>.<kind>`.
fn marker_of(shadow: &Path, kind: &str) -> PathBuf {
    let mut name = shadow.file_name().unwrap_or_default().to_os_string();
    name.push(".");
    name.push(kind);
    shadow.with_file_name(name)
}

/// The marker's whole content, as its non-empty lines.
fn marker_lines(shadow: &Path, kind: &str) -> Option<Vec<String>> {
    let text = std::fs::read_to_string(marker_of(shadow, kind)).ok()?;
    let lines: Vec<String> = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect();
    if lines.is_empty() { None } else { Some(lines) }
}

/// The marker's content as one number, 0 when it is missing or unreadable.
fn marker_u64(shadow: &Path, kind: &str) -> u64 {
    std::fs::read_to_string(marker_of(shadow, kind))
        .ok()
        .and_then(|text| text.trim().parse::<u64>().ok())
        .unwrap_or(0)
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Paths as bytes joined by NUL, for a `--stdin -z` list.
fn nul_joined(paths: &[Vec<u8>]) -> Vec<u8> {
    let mut out = Vec::new();
    for path in paths {
        out.extend_from_slice(path);
        out.push(0);
    }
    out
}

/// The NUL-separated paths of git output, as byte strings.
fn split_paths(bytes: &[u8]) -> impl Iterator<Item = Vec<u8>> + '_ {
    bytes
        .split(|b| *b == 0)
        .filter(|path| !path.is_empty())
        .map(|path| path.to_vec())
}

/// A path as text for a report: the transcript is UTF-8, so a name that is
/// not comes out lossy. The workspace itself is worked in bytes end to end.
fn lossy(path: &[u8]) -> String {
    String::from_utf8_lossy(path).into_owned()
}

/// The topmost prefix of `path` (as git writes it, `/`-separated) that sits
/// under an exclude name, if any. A pattern with no `/` is a plain directory
/// name and matches wherever it sits, the way it does in the exclude file
/// the tree was taken with, so a tracked `pkg/x/build/f` is caught by
/// `build` and not only a top-level `build/f`. A pattern with a `/` is
/// anchored to the top and matches a prefix of the path only. Patterns with
/// glob characters name nothing: the built-in excludes are plain names, and
/// a user's glob is not worth failing a spawn over.
fn excluded_ancestor(path: &str, excludes: &[String]) -> Option<String> {
    let mut prefix = String::new();
    for component in path.split('/') {
        if component.is_empty() {
            continue;
        }
        if !prefix.is_empty() {
            prefix.push('/');
        }
        prefix.push_str(component);
        for pattern in excludes {
            let pattern = pattern.trim_start_matches('/').trim_end_matches('/');
            if pattern.is_empty() || pattern.contains(['*', '?', '[', '\\']) {
                continue;
            }
            if !pattern.contains('/') {
                if component == pattern {
                    return Some(prefix);
                }
            } else if prefix == pattern {
                return Some(prefix);
            }
        }
    }
    None
}

/// Remove the stage directories and index files a restore left in the
/// shadow repos when the process died mid-write: `restore-stage-*`
/// directories and `index-stage-*` files, made by [`Snapshots::stage`]
/// and taken away when it and the write that used them end. Run when the
/// store opens, before any of them can be mistaken for a live stage. Only
/// names of exactly that shape, only directly inside a shadow repo (a
/// directory named by the hex of a canonical workspace path), and nothing
/// followed: a symlink of that name is unlinked, a directory of that name
/// goes with what it holds.
fn sweep_stage_leftovers(root: &Path) {
    let Ok(shadows) = std::fs::read_dir(root) else {
        return;
    };
    for shadow in shadows.flatten() {
        if !shadow.file_type().is_ok_and(|kind| kind.is_dir())
            || !is_shadow_name(&shadow.file_name())
        {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(shadow.path()) else {
            continue;
        };
        for entry in entries.flatten() {
            if !stage_leftover_name(&entry.file_name()) {
                continue;
            }
            let path = entry.path();
            let removed = match std::fs::symlink_metadata(&path) {
                Ok(meta) if meta.is_dir() => std::fs::remove_dir_all(&path),
                Ok(_) => std::fs::remove_file(&path),
                Err(_) => continue,
            };
            if let Err(e) = removed {
                tracing::warn!(path = %path.display(), "sweep a stage leftover: {e}");
            }
        }
    }
}

/// Whether `name` is a shadow repo's: the hex of the digest of a canonical
/// workspace path, as [`Snapshots::shadow_of`] names one.
fn is_shadow_name(name: &std::ffi::OsStr) -> bool {
    let bytes = name.as_encoded_bytes();
    bytes.len() == 64 && bytes.iter().all(|byte| byte.is_ascii_hexdigit())
}

/// Whether `name` is a stage directory or index file of a restore that
/// died mid-write: `restore-stage-<session>-<n>` or
/// `index-stage-<session>-<n>`, with `n` digits only, as
/// [`Snapshots::stage`] makes them. The session id carries dashes of its
/// own, so the last dash is the one before the number.
fn stage_leftover_name(name: &std::ffi::OsStr) -> bool {
    let bytes = name.as_encoded_bytes();
    let rest = bytes
        .strip_prefix(b"restore-stage-")
        .or_else(|| bytes.strip_prefix(b"index-stage-"));
    let Some(rest) = rest else {
        return false;
    };
    let Some(split) = rest.iter().rposition(|byte| *byte == b'-') else {
        return false;
    };
    let (session, n) = rest.split_at(split);
    !session.is_empty() && !n[1..].is_empty() && n[1..].iter().all(|byte| byte.is_ascii_digit())
}

/// Remove the restore temp files a dead process left in `workspace`:
/// `.rb-restore-<pid>-<n>` beside a file a restore was about to write and
/// never renamed over it ([`at::Dir::create_temp`]). The live ones stay —
/// another restore, maybe of another process, is mid-write with them.
/// Nothing is followed, and the walk is bounded: what the bound leaves
/// stays for the next sweep.
fn sweep_restore_temps(workspace: &Path) {
    /// The walk gives up after this many entries, so a sweep cannot spend
    /// unbounded time in one workspace.
    const BOUND: usize = 200_000;
    let mut stack = vec![workspace.to_path_buf()];
    let mut seen = 0usize;
    while let Some(dir) = stack.pop() {
        counted_sweep_read_dir();
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            seen += 1;
            if seen > BOUND {
                tracing::warn!(
                    workspace = %workspace.display(),
                    "a sweep for restore leftovers gave up at {BOUND} entries"
                );
                return;
            }
            let Ok(meta) = std::fs::symlink_metadata(entry.path()) else {
                continue;
            };
            // `.git` holds nothing a restore wrote, and its walk is the
            // most expensive one in the tree.
            if meta.is_dir() {
                if entry.file_name().as_encoded_bytes() != b".git" {
                    stack.push(entry.path());
                }
                continue;
            }
            if !meta.file_type().is_file() {
                continue;
            }
            if let Some(pid) = at::temp_pid(entry.file_name().as_encoded_bytes())
                && !pid_alive(pid)
            {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
}

// Test-only: how many directories the workspace sweep walk has read on
// this thread, so a test can tell a restore swept nothing. A
// thread-local, because tests run in parallel and one process-wide count
// would count another test's sweep.
#[cfg(test)]
thread_local! {
    static SWEEP_READ_DIRS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Test-only: [`SWEEP_READ_DIRS`]'s count for this thread.
#[cfg(test)]
fn sweep_read_dirs() -> usize {
    SWEEP_READ_DIRS.with(|count| count.get())
}

/// Note one more directory the workspace sweep walk is about to read, so
/// a test can assert a restore walked no workspace.
#[cfg(test)]
fn counted_sweep_read_dir() {
    SWEEP_READ_DIRS.with(|count| count.set(count.get() + 1));
}

#[cfg(not(test))]
#[inline]
fn counted_sweep_read_dir() {}

/// Whether a process `pid` is alive, by `/proc`. Where `/proc` cannot be
/// asked (off Linux) nothing can be told, so nothing is swept: leaving a
/// dead process's temp file is safer than taking a live one's.
fn pid_alive(pid: u32) -> bool {
    #[cfg(target_os = "linux")]
    {
        std::path::Path::new("/proc").is_dir()
            && std::path::Path::new(&format!("/proc/{pid}"))
                .try_exists()
                .unwrap_or(true)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pid;
        true
    }
}

/// The restore journal's directory under the store's root: one file per
/// running restore, made by [`RestoreJournal::begin`] right before a
/// restore's first write pass and taken away when the call ends. A
/// process that died mid-write leaves its entry behind, and the next
/// [`sweep_journaled_leftovers`] reads the journal to find the one
/// workspace worth walking — in place of walking every workspace before
/// every restore and apply.
fn journal_dir(root: &Path) -> PathBuf {
    root.join("restore-journal")
}

/// One entry of the restore journal, as it stands on disk.
#[derive(serde::Deserialize, serde::Serialize)]
struct JournalEntry {
    pid: u32,
    workspace: String,
}

/// The names journal entries take, apart per process: a process-wide
/// counter, so two restores one process runs at once never share a name.
static JOURNAL_N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// A restore's journal entry, and the taking of it away. Registered right
/// before a restore's first write pass and removed by drop on every path
/// out of the call — success, refusal, failure, early return — so only a
/// process that died mid-write leaves one behind.
struct RestoreJournal {
    /// The entry's path, already set when the write is attempted so a
    /// partial file is still taken away.
    path: PathBuf,
}

impl RestoreJournal {
    /// Register a restore of `workspace` under the store's `root`.
    /// A journal that cannot be written is no reason to refuse a restore:
    /// the entry then never exists, and the sweep of a later crash finds
    /// nothing to walk.
    fn begin(root: &Path, workspace: &Path) -> Self {
        let n = JOURNAL_N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let journal = Self {
            path: journal_dir(root).join(format!("{}-{n}.json", std::process::id())),
        };
        let entry = serde_json::to_vec(&JournalEntry {
            pid: std::process::id(),
            workspace: workspace.to_string_lossy().into_owned(),
        })
        .expect("a pid and a path serialize");
        // No fsync: an entry lost to a power cut names a restore whose
        // writes the same cut took with it.
        if let Err(e) = std::fs::create_dir_all(journal_dir(root))
            .and_then(|()| std::fs::write(&journal.path, entry))
        {
            tracing::warn!(path = %journal.path.display(), "journal a restore: {e}");
        }
        journal
    }
}

impl Drop for RestoreJournal {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Clean up after restores that died mid-write, by reading the journal
/// they registered in instead of walking workspaces. Each entry of a
/// process that is gone — never this process's own, whose entries belong
/// to restores it is still running — names the workspace its walk runs
/// on ([`sweep_restore_temps`], the same bound, the same rules), and the
/// entry goes with what it found. An entry of a live process stays, and
/// so does its workspace: another restore is mid-write there. A file that
/// is not an entry goes: the journal is nobody's scratch. With nothing
/// interrupted, the whole call is one `read_dir` of the journal.
fn sweep_journaled_leftovers(root: &Path) {
    let Ok(entries) = std::fs::read_dir(journal_dir(root)) else {
        return;
    };
    for entry in entries.flatten() {
        if !entry.file_type().is_ok_and(|kind| kind.is_file()) {
            continue;
        }
        let path = entry.path();
        let record = std::fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<JournalEntry>(&bytes).ok());
        let Some(record) = record else {
            let _ = std::fs::remove_file(&path);
            continue;
        };
        if record.pid == std::process::id() || pid_alive(record.pid) {
            continue;
        }
        sweep_restore_temps(Path::new(&record.workspace));
        let _ = std::fs::remove_file(&path);
    }
}

/// Test-only: what runs right before a restore removes or writes a path,
/// with the path, so a test can change the workspace at that moment.
#[cfg(test)]
type Hook = Option<Box<dyn FnMut(&[u8]) + Send>>;
#[cfg(not(test))]
type Hook = ();

/// Run the test hook, if any, for `path`.
fn run_hook(hook: &mut Hook, path: &[u8]) {
    #[cfg(test)]
    if let Some(hook) = hook.as_mut() {
        hook(path);
    }
    #[cfg(not(test))]
    let _ = (hook, path);
}

/// The file systems a restore changed, by device, each with one of its
/// directories open to flush it through ([`at::Dir::sync_filesystem`]).
type Touched = HashMap<u64, at::Dir>;

/// Note that `dir`'s file system was changed.
fn touch(touched: &mut Touched, dir: &at::Dir) -> std::io::Result<()> {
    let device = dir.device()?;
    if let std::collections::hash_map::Entry::Vacant(slot) = touched.entry(device) {
        slot.insert(dir.try_clone()?);
    }
    Ok(())
}

/// Flush every file system in `touched`, once each.
fn sync_all(touched: &Touched) -> std::io::Result<()> {
    for dir in touched.values() {
        dir.sync_filesystem()?;
    }
    Ok(())
}

/// How a restore writes its paths, shared by both of its write passes.
struct Writer {
    /// The workspace root (see `at`).
    root: Arc<at::Dir>,
    /// An apply's: the state each of its paths was in right before the
    /// last check against the side its merge judged. A write or removal
    /// that finds another state at its last step leaves the path alone.
    expect: Arc<Option<HashMap<Vec<u8>, Option<at::StatId>>>>,
    /// The paths the pre-restore snapshot holds: what a directory in the
    /// way of a file may hold for the write to take it away.
    indexed: Arc<HashSet<Vec<u8>>>,
    /// What a failed write adds to its reason about the removals this
    /// restore already made (see [`removed_note`]).
    removed_note: String,
}

/// Why one write did not happen: a path the restore leaves alone by rule,
/// or a write that failed.
enum Refused {
    Skipped(String),
    Failed(String),
}

/// A path's new file, written beside its destination and not yet renamed
/// over it: the temp's name and the state it was left in.
struct Pending {
    index: usize,
    path: Vec<u8>,
    temp: Vec<u8>,
    temp_id: at::StatId,
}

impl Writer {
    /// Write `paths` from their staged copies under `stage`, in two phases,
    /// and answer each path's outcome in `paths`' order.
    ///
    /// First every path's new file is written beside its destination,
    /// through parents opened without following a symlink (missing ones
    /// made). Then each file system those files are on is flushed once, so
    /// the disk holds every new file's data before any of them is renamed
    /// in. Then each is renamed over its destination after a last look at
    /// it. A rename is atomic, so after a crash at any point a path holds
    /// either what it held before or the whole new file, never a torn one;
    /// the restore's caller flushes once more after the last rename before
    /// it reports the restore done. One flush per file system in place of
    /// two per file: 0.1 s against 3.4 s for 500 files on btrfs here, and
    /// 3 s against minutes for 50,000.
    fn write_all(
        &self,
        stage: &Path,
        paths: &[Vec<u8>],
        touched: &mut Touched,
        hook: &mut Hook,
    ) -> Vec<(Vec<u8>, Result<(), Refused>)> {
        let mut outcomes: Vec<(usize, Vec<u8>, Result<(), Refused>)> = Vec::new();
        let mut pending: Vec<Pending> = Vec::new();
        for (index, path) in paths.iter().enumerate() {
            run_hook(hook, path);
            match self.prepare(stage, index, path, touched) {
                Ok(Some(ready)) => pending.push(ready),
                Ok(None) => outcomes.push((index, path.clone(), Ok(()))),
                Err(refused) => outcomes.push((index, path.clone(), Err(refused))),
            }
        }
        if !pending.is_empty() {
            match sync_all(touched) {
                Ok(()) => {
                    for ready in pending {
                        let landed = self.land(&ready);
                        outcomes.push((ready.index, ready.path, landed));
                    }
                }
                Err(e) => {
                    for ready in pending {
                        self.discard(&ready);
                        let why = format!("flushing the new file to disk failed: {e}");
                        outcomes.push((ready.index, ready.path, Err(Refused::Failed(why))));
                    }
                }
            }
        }
        outcomes.sort_by_key(|(index, _, _)| *index);
        outcomes
            .into_iter()
            .map(|(_, path, outcome)| (path, outcome))
            .collect()
    }

    /// The first phase for `path`: its new file written beside its
    /// destination from the staged copy, and its file system noted. `None`
    /// when nothing is left to rename: a gitlink is an empty directory, as
    /// git's checkout makes it, and making it is the whole write.
    fn prepare(
        &self,
        stage: &Path,
        index: usize,
        path: &[u8],
        touched: &mut Touched,
    ) -> Result<Option<Pending>, Refused> {
        let failed = |e: std::io::Error| Refused::Failed(e.to_string());
        let staged = stage.join(OsStr::from_bytes(path));
        let meta = std::fs::symlink_metadata(&staged).map_err(failed)?;
        let (reach, name) = at::reach(&self.root, path, true).map_err(failed)?;
        let dir = match reach {
            at::Reach::Dir(dir) => dir,
            at::Reach::Blocked => return Err(Refused::Skipped(PARENT_NOT_PLAIN.into())),
            at::Reach::Missing => {
                return Err(Refused::Failed(
                    "a parent directory could not be made".into(),
                ));
            }
        };
        touch(touched, &dir).map_err(failed)?;
        if meta.is_dir() {
            return dir.make_child(name).map(|()| None).map_err(failed);
        }
        let link;
        let mut file;
        let mut fill = if meta.is_symlink() {
            link = std::fs::read_link(&staged).map_err(failed)?;
            at::Fill::Link(link.as_os_str().as_bytes())
        } else {
            use std::os::unix::fs::PermissionsExt as _;
            file = std::fs::File::open(&staged).map_err(failed)?;
            at::Fill::File {
                content: &mut file,
                exec: meta.permissions().mode() & 0o111 != 0,
            }
        };
        let temp = dir.create_temp(&mut fill).map_err(failed)?;
        let temp_id = match dir.stat(&temp) {
            Ok(Some(id)) => id,
            Ok(None) => return Err(Refused::Failed("the new file vanished".into())),
            Err(e) => {
                let _ = dir.unlink(&temp);
                return Err(failed(e));
            }
        };
        Ok(Some(Pending {
            index,
            path: path.to_vec(),
            temp,
            temp_id,
        }))
    }

    /// The second phase for one path: its new file renamed over the
    /// destination, after a last look. The parents are opened again without
    /// following a symlink, and the new file must be the one the first
    /// phase wrote, untouched since.
    fn land(&self, ready: &Pending) -> Result<(), Refused> {
        let failed = |e: std::io::Error| Refused::Failed(e.to_string());
        let (reach, name) = at::reach(&self.root, &ready.path, false).map_err(failed)?;
        let dir = match reach {
            at::Reach::Dir(dir) => dir,
            // The temp is left where it is: the directory that holds it
            // can no longer be reached without following a link.
            at::Reach::Blocked => return Err(Refused::Skipped(PARENT_NOT_PLAIN.into())),
            at::Reach::Missing => {
                return Err(Refused::Failed(
                    "a parent directory went away before the new file was renamed in".into(),
                ));
            }
        };
        if dir.stat(&ready.temp).map_err(failed)? != Some(ready.temp_id) {
            return Err(Refused::Failed(
                "the new file changed before it was renamed in".into(),
            ));
        }
        let gone = |refused: Refused| {
            let _ = dir.unlink(&ready.temp);
            refused
        };
        // The last look: an apply's path still in the state it was in
        // before the check against the merge's side. What remains between
        // this and the rename is the rename itself, and a writer that
        // holds the old file open: its later writes land in the file the
        // rename replaced, which no snapshot has.
        let now = dir.stat(name).map_err(|e| gone(failed(e)))?;
        if let Some(want) = self
            .expect
            .as_ref()
            .as_ref()
            .and_then(|expect| expect.get(&ready.path))
            && now != *want
        {
            return Err(gone(Refused::Skipped(CHANGED_DURING_APPLY.into())));
        }
        if now.is_some_and(|now| now.is_dir()) {
            let indexed = |rel: &[u8]| self.indexed.contains(rel);
            if let Err(why) = dir.remove_tree(name, &ready.path, &indexed) {
                return Err(gone(Refused::Skipped(format!(
                    "the directory holds files no snapshot has: {why}"
                ))));
            }
        }
        dir.rename(&ready.temp, name).map_err(|e| gone(failed(e)))
    }

    /// Take away a first-phase file that will not be renamed in, when its
    /// directory is still reachable without following a link.
    fn discard(&self, ready: &Pending) {
        if let Ok((at::Reach::Dir(dir), _)) = at::reach(&self.root, &ready.path, false) {
            let _ = dir.unlink(&ready.temp);
        }
    }
}

/// Remove `path` under `root` the way a restore does: its parents opened
/// without following a symlink, the entry itself unlinked, never followed.
/// `Ok(false)` when it is already gone. With `expect`, a path found in
/// another state than the one noted for it is left alone. A removal notes
/// its file system in `touched`, for the restore's last flush.
fn remove_at(
    root: &at::Dir,
    path: &[u8],
    expect: Option<&HashMap<Vec<u8>, Option<at::StatId>>>,
    touched: &mut Touched,
) -> Result<bool, String> {
    let could_not = |e: std::io::Error| format!("could not remove: {e}");
    let (reach, name) = at::reach(root, path, false).map_err(could_not)?;
    let dir = match reach {
        at::Reach::Dir(dir) => dir,
        at::Reach::Blocked => return Err(PARENT_NOT_PLAIN.into()),
        at::Reach::Missing => return Ok(false),
    };
    if let Some(want) = expect.and_then(|expect| expect.get(path))
        && dir.stat(name).map_err(could_not)? != *want
    {
        return Err(CHANGED_DURING_APPLY.into());
    }
    match dir.unlink(name) {
        Ok(()) => {
            touch(touched, &dir).map_err(could_not)?;
            Ok(true)
        }
        Err(e) if e.raw_os_error() == Some(libc::ENOENT) => Ok(false),
        Err(e) => Err(could_not(e)),
    }
}

/// What a failed write of a restore says about the removals the restore
/// made before it: removals run first, so a write that fails after them
/// leaves neither the old file nor the new one. `kept` is whether the
/// state right before the restore was snapshotted and pushed for `/redo`
/// (a rewind's restore and an apply's are; a redo's is not).
fn removed_note(removed: &[String], kept: bool) -> String {
    if removed.is_empty() {
        return String::new();
    }
    const SHOWN: usize = 10;
    let mut names = removed
        .iter()
        .take(SHOWN)
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
    if removed.len() > SHOWN {
        names.push_str(&format!(" and {} more", removed.len() - SHOWN));
    }
    let keeper = if kept {
        "the snapshot taken right before it still holds them, and /redo puts them back"
    } else {
        "a redo takes no snapshot of its own, so only an earlier snapshot of the session \
         holds them"
    };
    format!(". This restore had already removed {names}: {keeper}")
}

/// Every symlink under `workspace`, as its path below it and its target,
/// found without following a link anywhere: each directory is opened from
/// its parent's descriptor with `O_NOFOLLOW`, `.git` directories are
/// skipped. More than `limit` entries, or anything unreadable, is an
/// error naming it, so a caller judging the tree fails closed.
pub fn symlinks_under(workspace: &Path, limit: usize) -> Result<Vec<(PathBuf, PathBuf)>, String> {
    Ok(at::links_under(workspace, limit)?
        .into_iter()
        .map(|(path, target)| {
            (
                PathBuf::from(OsStr::from_bytes(&path)),
                PathBuf::from(OsStr::from_bytes(&target)),
            )
        })
        .collect())
}

/// Whether every directory of `workspace/path`, up to the last, is a plain
/// directory: git's paths never cross a symlink, so one that does was made
/// after the tree was taken, and neither a write nor a removal goes through
/// it. A plain file in the way is just as unusable.
fn under_plain_dirs(workspace: &Path, path: &[u8]) -> bool {
    let segments: Vec<&[u8]> = path.split(|b| *b == b'/').collect();
    let mut dir = workspace.to_path_buf();
    for segment in &segments[..segments.len().saturating_sub(1)] {
        if segment.is_empty() {
            continue;
        }
        dir.push(OsStr::from_bytes(segment));
        match std::fs::symlink_metadata(&dir) {
            Ok(meta) if meta.is_symlink() => return false,
            Ok(meta) if !meta.is_dir() => return false,
            // Missing: git makes the directories it needs.
            _ => {}
        }
    }
    true
}

/// Whether `workspace/path` is a directory that holds a file no snapshot
/// has: git's checkout replaces a directory with the tree's file and takes
/// everything under it, so one unrecognized file keeps the directory.
async fn dir_holds_unsnapshotted(
    workspace: &Path,
    path: &[u8],
    indexed: &HashSet<Vec<u8>>,
) -> bool {
    let full = workspace.join(OsStr::from_bytes(path));
    let Ok(meta) = tokio::fs::symlink_metadata(&full).await else {
        return false;
    };
    if !meta.is_dir() {
        return false;
    }
    let prefix = workspace.as_os_str().as_encoded_bytes().len() + 1;
    let mut stack = vec![full];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = tokio::fs::read_dir(&dir).await else {
            return true;
        };
        let mut entries = entries;
        while let Ok(Some(entry)) = entries.next_entry().await {
            // `file_type` does not follow a symlink: a link to a directory
            // is a file the index either has or has not, not a directory
            // to walk through, out of the workspace maybe.
            let Ok(kind) = entry.file_type().await else {
                return true;
            };
            if kind.is_dir() {
                stack.push(entry.path());
            } else {
                let full = entry.path();
                let bytes = full.as_os_str().as_encoded_bytes();
                let Some(relative) = bytes.get(prefix..) else {
                    return true;
                };
                if !indexed.contains(relative) {
                    return true;
                }
            }
        }
    }
    false
}

/// One `--name-status` diff entry: a one-letter status and the path it is
/// about, as bytes. Rename detection is off, so no entry carries two paths.
#[derive(Clone)]
struct DiffEntry {
    status: u8,
    path: Vec<u8>,
}

/// The blob entries of an `ls-tree -z` listing, as `path → "<mode> <oid>"`.
/// A path the tree does not hold has no entry.
fn ls_tree_blobs(listing: &str) -> HashMap<String, String> {
    let mut blobs: HashMap<String, String> = HashMap::new();
    for entry in listing.split('\0') {
        let Some((meta, path)) = entry.split_once('\t') else {
            continue;
        };
        let mut fields = meta.split(' ');
        let (Some(mode), kind, Some(oid)) = (fields.next(), fields.next(), fields.next()) else {
            continue;
        };
        if kind.is_none_or(|kind| kind != "blob") {
            continue;
        }
        blobs.insert(path.to_string(), format!("{mode} {oid}"));
    }
    blobs
}

fn parse_name_status(bytes: &[u8]) -> Vec<DiffEntry> {
    let mut entries = Vec::new();
    let mut parts = bytes.split(|b| *b == 0);
    while let (Some(status), Some(path)) = (parts.next(), parts.next()) {
        if status.is_empty() || path.is_empty() {
            break;
        }
        entries.push(DiffEntry {
            status: status[0],
            path: path.to_vec(),
        });
    }
    entries
}

#[cfg(test)]
mod tests {
    use super::*;
    use rb_testing::TestDir;
    use std::fs::Permissions;
    use std::os::unix::fs::PermissionsExt as _;

    fn store(root: &Path, home: Option<PathBuf>) -> Snapshots {
        Snapshots::new(Exec::local(), root.to_path_buf(), home)
    }

    /// Fail the test, naming the prerequisite, when the host's git is too
    /// old for worktrees or does not run: the tests that call it exercise
    /// the isolated copies a worktree is made of, so passing without them
    /// would prove nothing.
    async fn require_worktrees(snapshots: &Snapshots) {
        assert!(
            snapshots.worktrees_supported().await,
            "this test needs `git` {}.{} or newer on PATH, for `git worktree`",
            MIN_GIT_FOR_WORKTREES.0,
            MIN_GIT_FOR_WORKTREES.1
        );
    }

    /// A store whose blanked global keys name an lfs filter, as a user with
    /// git-lfs installed has: the commands are blanked on every call into
    /// the shadow repo, and `required` has to go with them.
    fn lfs_store(root: &Path) -> Snapshots {
        Snapshots {
            exec: Exec::local(),
            root: root.to_path_buf(),
            home: None,
            locks: StdMutex::new(HashMap::new()),
            told: StdMutex::new(Vec::new()),
            blanked: vec![
                "filter.lfs.clean".to_string(),
                "filter.lfs.smudge".to_string(),
                "filter.lfs.process".to_string(),
            ],
            git_version: StdMutex::new(None),
            before_change: StdMutex::new(None),
            collections: StdMutex::new(Vec::new()),
        }
    }

    fn options() -> SnapshotOptions {
        SnapshotOptions::default()
    }

    /// The shadow repo of `workspace`, the way [`Snapshots`] computes it.
    fn shadow_of(root: &Path, workspace: &Path) -> PathBuf {
        let canonical = std::fs::canonicalize(workspace).unwrap();
        root.join(hex(&digest(canonical.as_os_str().as_encoded_bytes())))
    }

    /// The marker file of `kind` beside the shadow repo of `workspace`,
    /// computed the way [`Snapshots`] does.
    fn marker(root: &Path, workspace: &Path, kind: &str) -> PathBuf {
        let shadow = shadow_of(root, workspace);
        let mut name = shadow.file_name().unwrap().to_os_string();
        name.push(".");
        name.push(kind);
        shadow.with_file_name(name)
    }

    /// Stop the store from starting a background collection, which a test
    /// runtime would drop mid-run: the gc marker says one just ran.
    fn no_gc(root: &Path, workspace: &Path) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        std::fs::write(marker(root, workspace, "gc"), format!("{now}\n")).unwrap();
    }

    /// The journal entry a killed restore leaves behind: `pid` mid-write
    /// in `workspace`, its temps never renamed over their destinations.
    fn killed_restore(root: &Path, pid: u32, workspace: &Path) {
        let canonical = std::fs::canonicalize(workspace).unwrap();
        std::fs::create_dir_all(journal_dir(root)).unwrap();
        std::fs::write(
            journal_dir(root).join(format!("{pid}-0.json")),
            serde_json::to_vec(&JournalEntry {
                pid,
                workspace: canonical.to_string_lossy().into_owned(),
            })
            .unwrap(),
        )
        .unwrap();
    }

    /// The keyed entries of a chain, newest first.
    async fn chain_of(store: &Snapshots, session: &str, ws: &Path) -> Vec<ChainEntry> {
        match store.chain_state(session, ws).await {
            ChainState::Chain(entries) => entries,
            other => panic!("expected a chain, got {other:?}"),
        }
    }

    /// The gate a spawn is refused with is the one the apply's merge-tree
    /// invocation needs: `-X <strategy-option>` reached `git merge-tree`
    /// in 2.43 (v2.42.0's `builtin/merge-tree.c` has no strategy option),
    /// so a 2.40–2.42 git must be below it and never pass the gate only to
    /// fail every apply with a usage error.
    #[test]
    fn the_minimum_git_for_an_isolated_child_is_2_43() {
        assert_eq!(MIN_GIT_FOR_WORKTREES, (2, 43));
        for text in [
            "git version 2.40.1\n",
            "git version 2.41.0\n",
            "git version 2.42.5\n",
        ] {
            let v = parse_git_version(text).unwrap_or_else(|| panic!("{text:?}"));
            assert!(v < MIN_GIT_FOR_WORKTREES, "{text:?}");
        }
        for text in [
            "git version 2.43.0\n",
            "git version 2.56.0\n",
            // An Apple git appends its own tag after the numbers.
            "git version 2.46.0 (Apple Git-146)\n",
        ] {
            let v = parse_git_version(text).unwrap_or_else(|| panic!("{text:?}"));
            assert!(v >= MIN_GIT_FOR_WORKTREES, "{text:?}");
        }
        // A probe that answers nothing but success says no.
        assert_eq!(parse_git_version(""), None);
        assert_eq!(parse_git_version("git version\n"), None);
    }

    #[tokio::test]
    async fn takes_and_restores_a_workspace() {
        let dir = TestDir::new();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(ws.join("sub")).unwrap();
        std::fs::write(ws.join("a.txt"), "one\n").unwrap();
        std::fs::write(ws.join("sub").join("b.txt"), "two\n").unwrap();
        no_gc(dir.path(), &ws);
        let store = store(dir.path(), None);

        let status = store.snapshot("s1", &ws, &options(), Some("m1")).await;
        assert_eq!(status, SnapshotStatus::Taken { first: true });

        // The turn changes files: edits one, deletes one, creates two.
        std::fs::write(ws.join("a.txt"), "changed\n").unwrap();
        std::fs::remove_file(ws.join("sub").join("b.txt")).unwrap();
        std::fs::write(ws.join("created.txt"), "new\n").unwrap();
        std::fs::create_dir_all(ws.join("sub").join("deep")).unwrap();
        std::fs::write(ws.join("sub").join("deep").join("c.txt"), "deep\n").unwrap();

        let report = match store.restore("s1", &ws, &options(), "m1").await {
            RestoreOutcome::Restored(report) => report,
            other => panic!("restore did not happen: {other:?}"),
        };
        assert_eq!(report.restored, ["a.txt", "sub/b.txt"]);
        // The entries of a `--name-status` diff are ordered by path.
        assert_eq!(report.removed, ["created.txt", "sub/deep/c.txt"]);
        assert!(report.skipped.is_empty(), "{:?}", report.skipped);
        assert_eq!(std::fs::read_to_string(ws.join("a.txt")).unwrap(), "one\n");
        assert_eq!(
            std::fs::read_to_string(ws.join("sub").join("b.txt")).unwrap(),
            "two\n"
        );
        assert!(!ws.join("created.txt").exists());
        assert!(
            !ws.join("sub").join("deep").exists()
                || !ws.join("sub").join("deep").join("c.txt").exists()
        );
    }

    #[tokio::test]
    async fn counts_the_files_of_each_turn() {
        let dir = TestDir::new();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.txt"), "one\n").unwrap();
        no_gc(dir.path(), &ws);
        let store = store(dir.path(), None);
        store.snapshot("s1", &ws, &options(), Some("m1")).await;

        std::fs::write(ws.join("a.txt"), "two\n").unwrap();
        std::fs::write(ws.join("b.txt"), "new\n").unwrap();
        store.snapshot("s1", &ws, &options(), None).await;
        store.snapshot("s1", &ws, &options(), Some("m2")).await;

        let chain = chain_of(&store, "s1", &ws).await;
        let m1 = chain.iter().rev().find(|e| e.subject == "m1").unwrap();
        let m2 = chain.iter().rev().find(|e| e.subject == "m2").unwrap();
        assert_eq!(m1.files_changed, 2);
        assert_eq!(m2.files_changed, 0);
        // Another session in the workspace has no chain of its own.
        assert!(matches!(
            store.chain_state("s2", &ws).await,
            ChainState::Empty
        ));
    }

    #[tokio::test]
    async fn restores_links_and_exec_bits_not_targets() {
        let dir = TestDir::new();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.txt"), "one\n").unwrap();
        std::os::unix::fs::symlink("a.txt", ws.join("link.txt")).unwrap();
        std::fs::write(ws.join("run.sh"), "#!/bin/sh\ntrue\n").unwrap();
        std::fs::set_permissions(ws.join("run.sh"), Permissions::from_mode(0o755)).unwrap();
        no_gc(dir.path(), &ws);
        let store = store(dir.path(), None);
        store.snapshot("s1", &ws, &options(), Some("m1")).await;

        // The link now points elsewhere and the script lost its bit.
        std::fs::remove_file(ws.join("link.txt")).unwrap();
        std::os::unix::fs::symlink("elsewhere", ws.join("link.txt")).unwrap();
        std::fs::set_permissions(ws.join("run.sh"), Permissions::from_mode(0o644)).unwrap();

        store
            .restore("s1", &ws, &options(), "m1")
            .await
            .restored_report();
        assert_eq!(
            std::fs::read_link(ws.join("link.txt")).unwrap(),
            Path::new("a.txt"),
            "the link comes back as a link, pointing where it did"
        );
        let mode = std::fs::metadata(ws.join("run.sh"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o111, 0o111);
    }

    #[tokio::test]
    async fn leaves_ignored_paths_alone() {
        let dir = TestDir::new();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("gen.txt"), "one\n").unwrap();
        std::fs::write(ws.join("keep.txt"), "one\n").unwrap();
        no_gc(dir.path(), &ws);
        let store = store(dir.path(), None);
        store.snapshot("s1", &ws, &options(), Some("m1")).await;

        // The turn edits the generated file and the workspace starts
        // ignoring it.
        std::fs::write(ws.join("gen.txt"), "two\n").unwrap();
        std::fs::write(ws.join(".gitignore"), "gen.txt\n").unwrap();

        let report = store
            .restore("s1", &ws, &options(), "m1")
            .await
            .restored_report();
        // The `.gitignore` is a file the target tree does not have, so it
        // goes; the generated file is skipped, not restored.
        assert_eq!(report.removed, [".gitignore"]);
        let skipped = report
            .skipped
            .iter()
            .find(|(path, _)| path == "gen.txt")
            .expect("the now-ignored file is skipped");
        assert_eq!(skipped.1, "ignored now");
        assert_eq!(
            std::fs::read_to_string(ws.join("gen.txt")).unwrap(),
            "two\n",
            "an ignored path keeps its current content"
        );
    }

    /// A rewind to a tree that holds a symlink where the workspace now has
    /// a real directory must not remove anything through the link the
    /// checkout writes: `d/a` is taken away while `d` is still a
    /// directory, and the link the checkout plants afterwards points
    /// wherever it pointed. Before the removals ran after the checkout, so
    /// `remove_file(ws/d/a)` resolved through the new link and unlinked a
    /// file outside the workspace.
    #[tokio::test]
    async fn a_restore_never_removes_through_a_link_it_wrote() {
        let dir = TestDir::new();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("keep.txt"), "one\n").unwrap();
        // A directory outside the workspace, with a file the link reaches.
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("a"), "precious\n").unwrap();
        std::os::unix::fs::symlink("../outside", ws.join("d")).unwrap();
        no_gc(dir.path(), &ws);
        let store = store(dir.path(), None);
        store.snapshot("s1", &ws, &options(), Some("m1")).await;

        // The workspace turns the link into a real directory with a file
        // in it, and the turn's snapshot records that.
        std::fs::remove_file(ws.join("d")).unwrap();
        std::fs::create_dir_all(ws.join("d")).unwrap();
        std::fs::write(ws.join("d").join("a"), "inside\n").unwrap();
        store.snapshot("s1", &ws, &options(), Some("m2")).await;

        let report = store
            .restore("s1", &ws, &options(), "m1")
            .await
            .restored_report();
        // The file outside the workspace survived the rewind.
        assert_eq!(
            std::fs::read_to_string(outside.join("a")).unwrap(),
            "precious\n",
            "the link never reaches the outside file"
        );
        // The link is back and the tree's own state is whole.
        assert_eq!(
            std::fs::read_link(ws.join("d")).unwrap(),
            Path::new("../outside"),
            "the tree's link came back"
        );
        assert!(report.skipped.is_empty(), "{report:?}");
        assert_eq!(report.removed, ["d/a"], "{report:?}");
        assert_eq!(report.restored, ["d"], "{report:?}");
    }

    #[tokio::test]
    async fn keeps_a_file_that_was_ignored_when_the_tree_was_taken() {
        let dir = TestDir::new();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("secret.env"), "s3cret\n").unwrap();
        std::fs::write(ws.join(".gitignore"), "secret.env\n").unwrap();
        no_gc(dir.path(), &ws);
        let store = store(dir.path(), None);
        store.snapshot("s1", &ws, &options(), Some("m1")).await;

        // The turn un-ignores the file; git now has it in the index, and
        // the target tree never did. A restore that followed the diff
        // alone would delete it.
        std::fs::remove_file(ws.join(".gitignore")).unwrap();
        std::fs::write(ws.join("secret.env"), "changed\n").unwrap();
        let report = store
            .restore("s1", &ws, &options(), "m1")
            .await
            .restored_report();
        assert!(report.removed.is_empty(), "{:?}", report.removed);
        let skipped = report
            .skipped
            .iter()
            .find(|(path, _)| path == "secret.env")
            .expect("the file is skipped, not removed");
        assert_eq!(skipped.1, "ignored when the snapshot was taken");
        assert_eq!(
            std::fs::read_to_string(ws.join("secret.env")).unwrap(),
            "changed\n"
        );
    }

    #[tokio::test]
    async fn keeps_an_ignored_file_under_a_directory_that_must_go() {
        let dir = TestDir::new();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("foo"), "the file\n").unwrap();
        std::fs::write(ws.join("keep.txt"), "one\n").unwrap();
        no_gc(dir.path(), &ws);
        let store = store(dir.path(), None);
        store.snapshot("s1", &ws, &options(), Some("m1")).await;

        // The turn replaces the file with a directory holding an ignored
        // file. The restore must not wipe the directory to write the file
        // back: one file no snapshot has keeps it, and the file is skipped.
        std::fs::remove_file(ws.join("foo")).unwrap();
        std::fs::create_dir_all(ws.join("foo")).unwrap();
        std::fs::write(ws.join("foo").join("keys.env"), "s3cret\n").unwrap();
        std::fs::write(ws.join(".gitignore"), "keys.env\n").unwrap();
        let report = store
            .restore("s1", &ws, &options(), "m1")
            .await
            .restored_report();
        assert_eq!(
            std::fs::read_to_string(ws.join("foo").join("keys.env")).unwrap(),
            "s3cret\n",
            "the ignored file under the directory survives"
        );
        let skipped = report
            .skipped
            .iter()
            .find(|(path, _)| path == "foo")
            .expect("the directory in the way is skipped");
        assert_eq!(skipped.1, "the directory holds files no snapshot has");
    }

    /// Removals run before writes, so a write that fails after them
    /// leaves neither file of a rename. The report names what was removed
    /// and where it still is, and `/redo` puts it back: the write of
    /// `o/old.txt` fails (its staged copy vanishes right before the write,
    /// through the `before_change` hook), `n/new.txt` was
    /// already removed, and the redo brings `n/new.txt` back.
    #[tokio::test]
    async fn a_failed_write_names_the_removals_and_redo_brings_them_back() {
        let dir = TestDir::new();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(ws.join("o")).unwrap();
        std::fs::create_dir_all(ws.join("n")).unwrap();
        std::fs::write(ws.join("o").join("old.txt"), "old\n").unwrap();
        no_gc(dir.path(), &ws);
        let store = store(dir.path(), None);
        store.snapshot("s1", &ws, &options(), Some("m1")).await;

        // The turn renames o/old.txt to n/new.txt; the rewind removes the
        // new name and writes the old one back. The write fails after the
        // removal ran: right before it, the staged copy it writes from is
        // taken away, which fails for every user, root included.
        std::fs::remove_file(ws.join("o").join("old.txt")).unwrap();
        std::fs::write(ws.join("n").join("new.txt"), "new\n").unwrap();
        let shadow = shadow_of(dir.path(), &ws);
        let staged_gone = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let gone = staged_gone.clone();
        *store.before_change.lock().unwrap() = Some(Box::new(move |path| {
            if path != b"o/old.txt" {
                return;
            }
            for entry in std::fs::read_dir(&shadow).unwrap().flatten() {
                if entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("restore-stage-")
                {
                    let staged = entry.path().join("o").join("old.txt");
                    if std::fs::remove_file(&staged).is_ok() {
                        gone.store(true, std::sync::atomic::Ordering::SeqCst);
                    }
                }
            }
        }));
        let outcome = store.restore("s1", &ws, &options(), "m1").await;
        assert!(
            staged_gone.load(std::sync::atomic::Ordering::SeqCst),
            "the fault was injected: a staged copy of o/old.txt was removed"
        );
        let report = outcome.restored_report();
        assert_eq!(report.removed, ["n/new.txt"], "{report:?}");
        let (path, reason) = report
            .skipped
            .iter()
            .find(|(path, _)| path == "o/old.txt")
            .expect("the failed write is named");
        assert_eq!(path, "o/old.txt");
        assert!(reason.starts_with("not restored: "), "{reason}");
        assert!(
            reason.ends_with(
                ". This restore had already removed n/new.txt: the snapshot taken right before \
                 it still holds them, and /redo puts them back"
            ),
            "{reason}"
        );
        assert!(!ws.join("o").join("old.txt").exists());
        assert!(!ws.join("n").join("new.txt").exists());

        // The redo puts the state before the rewind back: the removed file
        // returns.
        let redone = store.redo("s1", &ws, &options()).await.restored_report();
        assert_eq!(
            std::fs::read_to_string(ws.join("n").join("new.txt")).unwrap(),
            "new\n",
            "the redo brought the removed file back: {redone:?}"
        );
    }

    /// A parent directory swapped for a symlink out of the workspace after
    /// the restore checked it is never followed: every removal and write
    /// opens its parents itself, one at a time and never through a link,
    /// so the files outside stay as they were and both paths are named.
    #[tokio::test]
    async fn a_parent_swapped_for_a_link_mid_restore_is_never_followed() {
        let dir = TestDir::new();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(ws.join("d")).unwrap();
        std::fs::write(ws.join("d").join("y"), "tree y\n").unwrap();
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("x"), "precious x\n").unwrap();
        std::fs::write(outside.join("y"), "precious y\n").unwrap();
        no_gc(dir.path(), &ws);
        let store = store(dir.path(), None);
        store.snapshot("s1", &ws, &options(), Some("m1")).await;

        // The turn adds d/x and changes d/y: the rewind removes one and
        // writes the other.
        std::fs::write(ws.join("d").join("x"), "added\n").unwrap();
        std::fs::write(ws.join("d").join("y"), "changed\n").unwrap();
        // Right before the restore touches its first path, d becomes a
        // link out of the workspace.
        let (d, real, out) = (ws.join("d"), ws.join("d.real"), outside.clone());
        *store.before_change.lock().unwrap() = Some(Box::new(move |_| {
            if !real.exists() {
                std::fs::rename(&d, &real).unwrap();
                std::os::unix::fs::symlink(&out, &d).unwrap();
            }
        }));
        let report = store
            .restore("s1", &ws, &options(), "m1")
            .await
            .restored_report();
        assert_eq!(
            std::fs::read_to_string(outside.join("x")).unwrap(),
            "precious x\n",
            "the removal never went through the link"
        );
        assert_eq!(
            std::fs::read_to_string(outside.join("y")).unwrap(),
            "precious y\n",
            "the write never went through the link"
        );
        assert!(report.removed.is_empty(), "{report:?}");
        assert!(report.restored.is_empty(), "{report:?}");
        for path in ["d/x", "d/y"] {
            assert!(
                report
                    .skipped
                    .iter()
                    .any(|(skipped, reason)| skipped == path && reason == PARENT_NOT_PLAIN),
                "{path}: {report:?}"
            );
        }
    }

    /// An edit that lands after the apply's last check against the merge's
    /// side, right before the write or the removal, is still not written
    /// over: each compares the path's state with the one noted before that
    /// check at its very last step, and leaves a changed path alone.
    #[tokio::test]
    async fn an_edit_after_the_last_check_is_not_written_over() {
        let dir = TestDir::new();
        let root = dir.path().join("root");
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.txt"), "one\n").unwrap();
        std::fs::write(ws.join("gone.txt"), "bye\n").unwrap();
        no_gc(dir.path(), &ws);
        let snapshots = store(&root, None);
        async fn tree_of(snapshots: &Snapshots, ws: &Path) -> String {
            match snapshots.snapshot_tree("s", ws, &options(), None).await {
                Ok(taken) => taken.tree,
                Err(TakeFailed::Refused(reason)) | Err(TakeFailed::Failed(reason)) => {
                    panic!("taken: {reason}")
                }
            }
        }
        // The side the merge judged, and the merged answer: a.txt written,
        // gone.txt removed.
        let judged = tree_of(&snapshots, &ws).await;
        std::fs::write(ws.join("a.txt"), "merged\n").unwrap();
        std::fs::remove_file(ws.join("gone.txt")).unwrap();
        let target = tree_of(&snapshots, &ws).await;
        // The workspace as the merge judged it, staged so the restore's
        // diff sees the removal.
        std::fs::write(ws.join("a.txt"), "one\n").unwrap();
        std::fs::write(ws.join("gone.txt"), "bye\n").unwrap();
        snapshots
            .git(&shadow_of(&root, &ws), &ws, &["add", "-A"], None)
            .await
            .expect("staged");
        // The user's edits land after the check, right before each change.
        let (a, gone) = (ws.join("a.txt"), ws.join("gone.txt"));
        *snapshots.before_change.lock().unwrap() = Some(Box::new(move |path| match path {
            b"a.txt" => std::fs::write(&a, "the user's late edit\n").unwrap(),
            b"gone.txt" => std::fs::write(&gone, "kept by the user\n").unwrap(),
            _ => {}
        }));
        let only = HashSet::from([b"a.txt".to_vec(), b"gone.txt".to_vec()]);
        let absent = HashSet::new();
        let report = match snapshots
            .restore_chain(RestoreCall {
                session_id: "s",
                workspace: &ws,
                shadow: &shadow_of(&root, &ws),
                options: &options(),
                target: &target,
                push_current: false,
                only: Some(&only),
                judged: Some((&judged, &absent)),
            })
            .await
        {
            RestoreOutcome::Restored(report) => report,
            other => panic!("restore did not happen: {other:?}"),
        };
        assert_eq!(
            std::fs::read_to_string(ws.join("a.txt")).unwrap(),
            "the user's late edit\n",
            "the late edit was not written over"
        );
        assert_eq!(
            std::fs::read_to_string(ws.join("gone.txt")).unwrap(),
            "kept by the user\n",
            "the late edit was not removed"
        );
        let mut skipped = report.skipped.clone();
        skipped.sort();
        assert_eq!(
            skipped,
            [
                ("a.txt".to_string(), CHANGED_DURING_APPLY.to_string()),
                ("gone.txt".to_string(), CHANGED_DURING_APPLY.to_string()),
            ],
            "{report:?}"
        );
        assert!(report.restored.is_empty(), "{report:?}");
        assert!(report.removed.is_empty(), "{report:?}");
    }

    #[tokio::test]
    async fn honors_the_repository_around_the_workspace() {
        let dir = TestDir::new();
        let repo = dir.path().join("repo");
        let ws = repo.join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.txt"), "one\n").unwrap();
        // The user's repository is the parent of the workspace; its root
        // `.gitignore` says what the whole repository leaves out.
        std::fs::write(repo.join(".gitignore"), "out/\n*.log\n").unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(&repo)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_SYSTEM", "/dev/null")
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {out:?}");
        };
        git(&["init", "-q"]);
        no_gc(dir.path(), &ws);
        let store = store(dir.path(), None);
        store.snapshot("s1", &ws, &options(), Some("m1")).await;

        // The turn makes what the parent's rules exclude.
        std::fs::create_dir_all(ws.join("out")).unwrap();
        std::fs::write(ws.join("out").join("gen.o"), "compiled\n").unwrap();
        std::fs::write(ws.join("run.log"), "logged\n").unwrap();
        let report = store
            .restore("s1", &ws, &options(), "m1")
            .await
            .restored_report();
        assert!(
            report.removed.is_empty(),
            "the parent's rules keep their files: {report:?}"
        );
        assert_eq!(
            std::fs::read_to_string(ws.join("out").join("gen.o")).unwrap(),
            "compiled\n"
        );
        assert_eq!(
            std::fs::read_to_string(ws.join("run.log")).unwrap(),
            "logged\n"
        );
        assert!(
            report
                .skipped
                .iter()
                .filter(|(path, _)| path.ends_with(".log") || path.starts_with("out/"))
                .all(|(_, reason)| reason == "ignored now"),
            "{report:?}"
        );
    }

    #[tokio::test]
    async fn honors_the_repositorys_info_exclude() {
        let dir = TestDir::new();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.txt"), "one\n").unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(&ws)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_SYSTEM", "/dev/null")
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {out:?}");
        };
        git(&["init", "-q"]);
        std::fs::write(ws.join(".git").join("info").join("exclude"), "data/\n").unwrap();
        no_gc(dir.path(), &ws);
        let store = store(dir.path(), None);
        store.snapshot("s1", &ws, &options(), Some("m1")).await;

        // The turn makes what the repository's info/exclude leaves out.
        std::fs::create_dir_all(ws.join("data")).unwrap();
        std::fs::write(ws.join("data").join("keys.env"), "s3cret\n").unwrap();
        let report = store
            .restore("s1", &ws, &options(), "m1")
            .await
            .restored_report();
        assert!(report.removed.is_empty(), "{report:?}");
        assert_eq!(
            std::fs::read_to_string(ws.join("data").join("keys.env")).unwrap(),
            "s3cret\n",
            "the repository's own exclude file keeps its files"
        );
    }

    #[tokio::test]
    async fn keeps_a_path_the_options_stopped_excluding() {
        let dir = TestDir::new();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(ws.join("data")).unwrap();
        std::fs::write(ws.join("data").join("x.txt"), "excluded then\n").unwrap();
        std::fs::write(ws.join("a.txt"), "one\n").unwrap();
        no_gc(dir.path(), &ws);
        let store = store(dir.path(), None);
        let mut with_data = options();
        with_data.exclude = vec!["data/".to_string()];
        store.snapshot("s1", &ws, &with_data, Some("m1")).await;

        // The option is dropped, so nothing ignores `data/` now: only the
        // list the snapshot stored keeps the restore from deleting it.
        let report = store
            .restore("s1", &ws, &options(), "m1")
            .await
            .restored_report();
        assert!(report.removed.is_empty(), "{report:?}");
        assert_eq!(
            std::fs::read_to_string(ws.join("data").join("x.txt")).unwrap(),
            "excluded then\n"
        );
        let skipped = report
            .skipped
            .iter()
            .find(|(path, _)| path == "data/x.txt")
            .expect("the path is skipped, not removed");
        assert_eq!(skipped.1, "ignored when the snapshot was taken");
    }

    #[tokio::test]
    async fn literal_pathnames_and_colons_round_trip() {
        let dir = TestDir::new();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("[ab].txt"), "the literal one\n").unwrap();
        std::fs::write(ws.join("a.txt"), "one\n").unwrap();
        std::fs::write(ws.join("we:ird.txt"), "colon\n").unwrap();
        no_gc(dir.path(), &ws);
        let store = store(dir.path(), None);
        store.snapshot("s1", &ws, &options(), Some("m1")).await;

        // The turn deletes the literal `[ab].txt` and the colon name, and
        // `a.txt` becomes ignored, so only the ignored-now check speaks for
        // it: as a glob, `[ab].txt` would have matched and rewritten it.
        std::fs::remove_file(ws.join("[ab].txt")).unwrap();
        std::fs::remove_file(ws.join("we:ird.txt")).unwrap();
        std::fs::write(ws.join("a.txt"), "changed\n").unwrap();
        std::fs::write(ws.join(".gitignore"), "a.txt\n").unwrap();
        let report = store
            .restore("s1", &ws, &options(), "m1")
            .await
            .restored_report();
        assert_eq!(
            std::fs::read_to_string(ws.join("[ab].txt")).unwrap(),
            "the literal one\n"
        );
        assert_eq!(
            std::fs::read_to_string(ws.join("we:ird.txt")).unwrap(),
            "colon\n"
        );
        assert_eq!(
            std::fs::read_to_string(ws.join("a.txt")).unwrap(),
            "changed\n",
            "the ignored file is not restored through a glob match"
        );
        assert!(
            report.restored.contains(&"[ab].txt".to_string()),
            "{report:?}"
        );
    }

    #[tokio::test]
    async fn restores_fifty_thousand_paths_at_once() {
        let dir = TestDir::new();
        let ws = dir.path().join("ws");
        // Names long enough that the list is past the kernel's argument
        // limit: only a `--stdin` list can carry it.
        let name = |n: u32| format!("dir{:02}/file-with-a-long-name-{n:06}.txt", n % 100);
        for n in 0..50_000u32 {
            let path = ws.join(name(n));
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, format!("{n}\n")).unwrap();
        }
        no_gc(dir.path(), &ws);
        let store = store(dir.path(), None);
        let mut opts = options();
        opts.max_files = 100_000;
        store.snapshot("s1", &ws, &opts, Some("m1")).await;

        // Every file changed after the snapshot: all of them go back in one
        // checkout whose path list came by stdin.
        for n in 0..50_000u32 {
            let path = ws.join(name(n));
            if n % 7 == 0 {
                std::fs::write(&path, "changed\n").unwrap();
            } else {
                std::fs::remove_file(&path).unwrap();
            }
        }
        let report = store
            .restore("s1", &ws, &opts, "m1")
            .await
            .restored_report();
        assert_eq!(
            report.restored.len(),
            50_000,
            "{:?}",
            report.skipped.first()
        );
        assert_eq!(std::fs::read_to_string(ws.join(name(7))).unwrap(), "7\n");
        assert_eq!(
            std::fs::read_to_string(ws.join(name(49_999))).unwrap(),
            "49999\n"
        );
    }

    #[tokio::test]
    async fn snapshots_through_a_required_filter() {
        let dir = TestDir::new();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join(".gitattributes"), "*.bin filter=lfs\n").unwrap();
        std::fs::write(ws.join("x.bin"), "binary-ish\n").unwrap();
        no_gc(dir.path(), &ws);
        let store = lfs_store(dir.path());
        let taken = store.snapshot("s1", &ws, &options(), Some("m1")).await;
        assert!(matches!(taken, SnapshotStatus::Taken { .. }), "{taken:?}");

        // git-lfs sets `filter.lfs.required = true` beside its commands.
        // The commands are blanked on the way in; `required` has to be
        // blanked with them or every add fails on the empty filter.
        let shadow = shadow_of(dir.path(), &ws);
        let mut config = std::fs::read_to_string(shadow.join("config")).unwrap();
        config.push_str("[filter \"lfs\"]\n\trequired = true\n");
        std::fs::write(shadow.join("config"), config).unwrap();
        std::fs::write(ws.join("y.bin"), "more\n").unwrap();
        let taken = store.snapshot("s1", &ws, &options(), Some("m2")).await;
        assert!(
            matches!(taken, SnapshotStatus::Taken { .. }),
            "a required filter that is blanked must not fail the snapshot: {taken:?}"
        );
    }

    #[tokio::test]
    async fn rejudges_a_workspace_that_grew() {
        let dir = TestDir::new();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.txt"), "one\n").unwrap();
        std::fs::write(ws.join("b.txt"), "two\n").unwrap();
        no_gc(dir.path(), &ws);
        let store = store(dir.path(), None);
        let mut opts = options();
        opts.max_files = 3;
        assert!(matches!(
            store.snapshot("s1", &ws, &opts, Some("m1")).await,
            SnapshotStatus::Taken { .. }
        ));

        // The workspace grows past the limit; the judgment only comes round
        // again every `REJUDGE_EVERY` snapshots.
        std::fs::write(ws.join("c.txt"), "three\n").unwrap();
        std::fs::write(ws.join("d.txt"), "four\n").unwrap();
        let mut refused_at = None;
        for n in 2..=22 {
            if matches!(
                store
                    .snapshot("s1", &ws, &opts, Some(&format!("m{n}")))
                    .await,
                SnapshotStatus::Refused { .. }
            ) {
                refused_at = Some(n);
                break;
            }
        }
        assert_eq!(refused_at, Some(21), "the growth is caught on re-judgment");
    }

    #[tokio::test]
    async fn reraises_a_refusal_when_the_limits_change() {
        let dir = TestDir::new();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.txt"), "one\n").unwrap();
        std::fs::write(ws.join("b.txt"), "two\n").unwrap();
        no_gc(dir.path(), &ws);
        let store = store(dir.path(), None);
        let mut tight = options();
        tight.max_files = 1;
        let status = store.snapshot("s1", &ws, &tight, Some("m1")).await;
        assert!(
            matches!(status, SnapshotStatus::Refused { .. }),
            "{status:?}"
        );

        // The refusal is keyed by the limits that made it: raising them
        // judges the workspace again instead of staying refused.
        let status = store.snapshot("s1", &ws, &options(), Some("m2")).await;
        assert!(
            matches!(status, SnapshotStatus::Taken { .. }),
            "a new limit judges anew: {status:?}"
        );
    }

    #[tokio::test]
    async fn judges_a_repo_whose_first_listing_failed() {
        let dir = TestDir::new();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.txt"), "one\n").unwrap();
        std::fs::write(ws.join("b.txt"), "two\n").unwrap();
        no_gc(dir.path(), &ws);
        let store = store(dir.path(), None);
        let canonical = std::fs::canonicalize(&ws).unwrap();
        let shadow = store.shadow_of(&canonical);

        // A repo that was initialized but never judged: the listing failed
        // (here the index is unreadable), so no judgment marker was written
        // and the workspace was never sized. The next call judges it.
        store.ensure_repo(&canonical, &shadow).await.unwrap();
        let mut opts = options();
        opts.max_files = 1;
        std::fs::create_dir_all(shadow.join("index")).unwrap();
        let status = store.snapshot("s1", &ws, &opts, Some("m1")).await;
        assert!(
            matches!(status, SnapshotStatus::Failed { .. }),
            "{status:?}"
        );
        assert!(
            !marker(dir.path(), &ws, "refused").exists(),
            "a failed listing refuses nothing"
        );

        // The failure is not sticky: the next call judges the workspace.
        std::fs::remove_dir_all(shadow.join("index")).unwrap();
        let status = store.snapshot("s1", &ws, &opts, Some("m1")).await;
        assert!(
            matches!(status, SnapshotStatus::Refused { .. }),
            "{status:?}"
        );
    }

    #[tokio::test]
    async fn removes_a_stale_index_lock() {
        let dir = TestDir::new();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.txt"), "one\n").unwrap();
        no_gc(dir.path(), &ws);
        let store = store(dir.path(), None);
        store.snapshot("s1", &ws, &options(), Some("m1")).await;

        // A git call the timeout killed leaves the shadow's lock behind.
        let shadow = shadow_of(dir.path(), &ws);
        std::fs::write(shadow.join("index.lock"), "stale\n").unwrap();
        let status = store.snapshot("s1", &ws, &options(), None).await;
        assert!(matches!(status, SnapshotStatus::Taken { .. }), "{status:?}");
        assert!(!shadow.join("index.lock").exists(), "the stale lock went");
    }

    #[tokio::test]
    async fn redoes_every_restore_in_turn() {
        let dir = TestDir::new();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.txt"), "zero\n").unwrap();
        no_gc(dir.path(), &ws);
        let store = store(dir.path(), None);
        store.snapshot("s1", &ws, &options(), Some("m1")).await;
        std::fs::write(ws.join("a.txt"), "one\n").unwrap();
        store.snapshot("s1", &ws, &options(), None).await;
        store.snapshot("s1", &ws, &options(), Some("m2")).await;
        std::fs::write(ws.join("a.txt"), "two\n").unwrap();
        std::fs::write(ws.join("hand.txt"), "made by hand\n").unwrap();
        store.snapshot("s1", &ws, &options(), None).await;

        // Undo twice: back to m2's tree, then to m1's. Each restore pushes
        // the state it displaced onto the redo stack.
        store
            .restore("s1", &ws, &options(), "m2")
            .await
            .restored_report();
        assert_eq!(std::fs::read_to_string(ws.join("a.txt")).unwrap(), "one\n");
        store
            .restore("s1", &ws, &options(), "m1")
            .await
            .restored_report();
        assert_eq!(std::fs::read_to_string(ws.join("a.txt")).unwrap(), "zero\n");
        assert!(!ws.join("hand.txt").exists());

        // Redo twice: forward through the same states, the hand edit
        // included, and then nothing more to put back.
        let report = store.redo("s1", &ws, &options()).await.restored_report();
        assert_eq!(std::fs::read_to_string(ws.join("a.txt")).unwrap(), "one\n");
        assert!(report.removed.is_empty(), "{report:?}");
        let report = store.redo("s1", &ws, &options()).await.restored_report();
        assert_eq!(
            std::fs::read_to_string(ws.join("a.txt")).unwrap(),
            "two\n",
            "the second redo reaches the state the first undo displaced"
        );
        assert_eq!(
            std::fs::read_to_string(ws.join("hand.txt")).unwrap(),
            "made by hand\n",
            "a hand edit made after the last turn comes back byte for byte"
        );
        assert!(report.removed.is_empty(), "{report:?}");
        assert_eq!(report.restored, ["a.txt", "hand.txt"], "{report:?}");
        match store.redo("s1", &ws, &options()).await {
            RestoreOutcome::Unavailable(reason) => {
                assert!(reason.contains("no code restore"), "{reason}");
            }
            other => panic!("the stack is empty: {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_turns_keyed_snapshot_empties_the_redo_stack() {
        let dir = TestDir::new();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.txt"), "one\n").unwrap();
        no_gc(dir.path(), &ws);
        let store = store(dir.path(), None);
        store.snapshot("s1", &ws, &options(), Some("m1")).await;

        std::fs::write(ws.join("a.txt"), "two\n").unwrap();
        store
            .restore("s1", &ws, &options(), "m1")
            .await
            .restored_report();
        assert_eq!(std::fs::read_to_string(ws.join("a.txt")).unwrap(), "one\n");

        // A turn runs on the workspace: its keyed snapshot is the new
        // baseline, and what a redo would step over is history.
        std::fs::write(ws.join("a.txt"), "three\n").unwrap();
        store.snapshot("s1", &ws, &options(), Some("m2")).await;
        match store.redo("s1", &ws, &options()).await {
            RestoreOutcome::Unavailable(reason) => {
                assert!(reason.contains("no code restore"), "{reason}");
            }
            other => panic!("nothing to redo over a new turn: {other:?}"),
        }
        assert_eq!(
            std::fs::read_to_string(ws.join("a.txt")).unwrap(),
            "three\n"
        );
    }

    #[tokio::test]
    async fn redo_before_any_restore_says_so() {
        let dir = TestDir::new();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.txt"), "one\n").unwrap();
        no_gc(dir.path(), &ws);
        let store = store(dir.path(), None);
        store.snapshot("s1", &ws, &options(), Some("m1")).await;
        match store.redo("s1", &ws, &options()).await {
            RestoreOutcome::Unavailable(reason) => {
                assert!(reason.contains("no code restore"), "{reason}");
            }
            other => panic!("nothing to redo: {other:?}"),
        }
    }

    /// Only the session's own keyed snapshot empties its redo stack, so a
    /// redo used to step over another session's turns in the same
    /// workspace: A restores, B works, A's `/redo` reverts B's files. The
    /// shadow's turn count closes it — any session's attempt after the
    /// entry was pushed makes the redo refuse.
    #[tokio::test]
    async fn a_redo_refuses_over_another_sessions_turns() {
        let dir = TestDir::new();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.txt"), "one\n").unwrap();
        no_gc(dir.path(), &ws);
        let store = store(dir.path(), None);
        store.snapshot("s1", &ws, &options(), Some("m1")).await;

        // Session A restores; its stack entry is stamped with the turn
        // count of the shadow repo the two sessions share.
        std::fs::write(ws.join("a.txt"), "two\n").unwrap();
        store
            .restore("s1", &ws, &options(), "m1")
            .await
            .restored_report();
        assert_eq!(std::fs::read_to_string(ws.join("a.txt")).unwrap(), "one\n");

        // Session B runs a turn in the same workspace. It clears nothing
        // of A's — the stack marker is per session — but it counts.
        std::fs::write(ws.join("a.txt"), "by session two\n").unwrap();
        store.snapshot("s2", &ws, &options(), Some("m9")).await;

        match store.redo("s1", &ws, &options()).await {
            RestoreOutcome::Unavailable(reason) => {
                assert_eq!(
                    reason,
                    "Files changed since that restore (another session or a \
                     later turn); nothing redone.",
                    "the refusal names what happened, in one line"
                );
            }
            other => panic!("a redo must not step over B's turn: {other:?}"),
        }
        assert_eq!(
            std::fs::read_to_string(ws.join("a.txt")).unwrap(),
            "by session two\n",
            "nothing was put back over the other session's work"
        );

        // B's unkeyed end-of-turn snapshot counts for nothing new, and A
        // stays refused until a restore of its own pushes a fresh entry.
        store.snapshot("s2", &ws, &options(), None).await;
        store.snapshot("s1", &ws, &options(), None).await;
        match store.redo("s1", &ws, &options()).await {
            RestoreOutcome::Unavailable(reason) => {
                assert!(
                    reason.contains("another session or a later turn"),
                    "{reason}"
                );
            }
            other => panic!("still refused: {other:?}"),
        }

        // A new restore repushes under the current count, and a redo of it
        // works again: the guard refuses changes, not the redo itself.
        std::fs::write(ws.join("a.txt"), "three\n").unwrap();
        store
            .restore("s1", &ws, &options(), "m1")
            .await
            .restored_report();
        let report = store.redo("s1", &ws, &options()).await.restored_report();
        assert_eq!(report.restored, ["a.txt"], "{report:?}");
        assert_eq!(
            std::fs::read_to_string(ws.join("a.txt")).unwrap(),
            "three\n"
        );
    }

    /// A session's own turn whose snapshot is refused — the workspace grew
    /// past its limits — never clears the stack, but the files may have
    /// changed all the same: the attempt counts, and the redo refuses.
    #[tokio::test]
    async fn a_redo_refuses_over_a_turn_whose_snapshot_was_refused() {
        let dir = TestDir::new();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.txt"), "one\n").unwrap();
        no_gc(dir.path(), &ws);
        let store = store(dir.path(), None);
        store.snapshot("s1", &ws, &options(), Some("m1")).await;

        std::fs::write(ws.join("a.txt"), "two\n").unwrap();
        store
            .restore("s1", &ws, &options(), "m1")
            .await
            .restored_report();
        assert_eq!(std::fs::read_to_string(ws.join("a.txt")).unwrap(), "one\n");

        // The turn's keyed attempt is refused by the limits; the entry the
        // restore pushed stays, but the turn ran.
        std::fs::write(ws.join("a.txt"), "changed by the refused turn\n").unwrap();
        let tight = SnapshotOptions {
            max_files: 0,
            ..options()
        };
        match store.snapshot("s1", &ws, &tight, Some("m2")).await {
            SnapshotStatus::Refused { .. } => {}
            other => panic!("no files fit a limit of zero: {other:?}"),
        }
        match store.redo("s1", &ws, &options()).await {
            RestoreOutcome::Unavailable(reason) => {
                assert!(
                    reason.contains("another session or a later turn"),
                    "{reason}"
                );
            }
            other => panic!("a redo must not step over the refused turn: {other:?}"),
        }
        assert_eq!(
            std::fs::read_to_string(ws.join("a.txt")).unwrap(),
            "changed by the refused turn\n"
        );
    }

    /// The same for a turn whose snapshot failed: a git call that dies
    /// leaves the files of the turn in place, so the attempt counts
    /// against the entries pushed before it.
    #[tokio::test]
    async fn a_redo_refuses_over_a_turn_whose_snapshot_failed() {
        let dir = TestDir::new();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.txt"), "one\n").unwrap();
        no_gc(dir.path(), &ws);
        let store = store(dir.path(), None);
        store.snapshot("s1", &ws, &options(), Some("m1")).await;

        std::fs::write(ws.join("a.txt"), "two\n").unwrap();
        store
            .restore("s1", &ws, &options(), "m1")
            .await
            .restored_report();

        // Every later git call of the shadow dies on an index.lock that is
        // a directory, which the stale-lock cleanup cannot remove.
        std::fs::write(ws.join("a.txt"), "changed by the failed turn\n").unwrap();
        let shadow = shadow_of(dir.path(), &ws);
        std::fs::create_dir_all(shadow.join("index.lock")).unwrap();
        match store.snapshot("s1", &ws, &options(), Some("m2")).await {
            SnapshotStatus::Failed { .. } => {}
            other => panic!("git cannot write the index: {other:?}"),
        }
        match store.redo("s1", &ws, &options()).await {
            RestoreOutcome::Unavailable(reason) => {
                assert!(
                    reason.contains("another session or a later turn"),
                    "{reason}"
                );
            }
            other => panic!("a redo must not step over the failed turn: {other:?}"),
        }
        assert_eq!(
            std::fs::read_to_string(ws.join("a.txt")).unwrap(),
            "changed by the failed turn\n"
        );
    }

    /// The turn that grew a workspace past its limits is the turn to
    /// rewind, so a standing refusal must not lock the chain away from the
    /// restore and the counts.
    #[tokio::test]
    async fn a_refusal_does_not_block_the_chain_that_exists() {
        let dir = TestDir::new();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.txt"), "one\n").unwrap();
        no_gc(dir.path(), &ws);
        let store = store(dir.path(), None);
        let generous = SnapshotOptions {
            max_files: 100,
            ..options()
        };
        store.snapshot("s1", &ws, &generous, Some("m1")).await;

        // The agent's turn grows the workspace; the next judgment, under
        // tighter limits, refuses it.
        std::fs::write(ws.join("b.txt"), "grown\n").unwrap();
        std::fs::write(ws.join("c.txt"), "grown\n").unwrap();
        let tight = SnapshotOptions {
            max_files: 2,
            ..options()
        };
        match store.snapshot("s1", &ws, &tight, Some("m2")).await {
            SnapshotStatus::Refused { .. } => {}
            other => panic!("three files over a limit of two: {other:?}"),
        }
        let reason = store
            .refusal_of(&ws, &tight)
            .expect("the refusal stands for new snapshots under these limits");
        assert!(reason.contains("max_files"), "{reason}");

        // The chain from before the refusal still fills the picker's
        // counts, and the turn that caused it can still be rewound.
        match store.chain_state("s1", &ws).await {
            ChainState::Chain(entries) => {
                assert!(entries.iter().any(|e| e.subject == "m1"), "{entries:?}");
                assert!(
                    !entries.iter().any(|e| e.subject == "m2"),
                    "the refused turn has no snapshot: {entries:?}"
                );
            }
            other => panic!("the chain exists whatever stands: {other:?}"),
        }
        let report = store
            .restore("s1", &ws, &tight, "m1")
            .await
            .restored_report();
        assert!(report.skipped.is_empty(), "{report:?}");
        assert_eq!(report.removed, ["b.txt", "c.txt"], "{report:?}");
        assert_eq!(std::fs::read_to_string(ws.join("a.txt")).unwrap(), "one\n");
    }

    #[tokio::test]
    async fn a_passing_judgment_clears_a_standing_refusal() {
        let dir = TestDir::new();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.txt"), "one\n").unwrap();
        std::fs::write(ws.join("b.txt"), "two\n").unwrap();
        no_gc(dir.path(), &ws);
        let store = store(dir.path(), None);
        let one = SnapshotOptions {
            max_files: 1,
            ..options()
        };
        match store.snapshot("s1", &ws, &one, Some("m1")).await {
            SnapshotStatus::Refused { .. } => {}
            other => panic!("two files over a limit of one: {other:?}"),
        }
        let reason = store.refusal_of(&ws, &one).expect("the refusal stands");
        assert!(reason.contains("max_files"), "{reason}");
        assert!(
            store.refusal_of(&ws, &options()).is_none(),
            "a refusal under other limits is not standing"
        );

        // The limits rise: the workspace is judged again, passes, and the
        // marker is gone — not a refusal that shadows the chain forever.
        match store.snapshot("s1", &ws, &options(), Some("m1")).await {
            SnapshotStatus::Taken { .. } => {}
            other => panic!("the default limits take it: {other:?}"),
        }
        assert!(
            !marker(dir.path(), &ws, "refused").exists(),
            "a passing judgment clears the refusal"
        );
        assert!(store.refusal_of(&ws, &one).is_none());
        match store.chain_state("s1", &ws).await {
            ChainState::Chain(entries) => {
                assert_eq!(entries.len(), 1, "{entries:?}");
            }
            other => panic!("the chain is a chain: {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_symlinked_parent_is_replaced_by_the_trees_directory() {
        let dir = TestDir::new();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(ws.join("d")).unwrap();
        std::fs::write(ws.join("a.txt"), "one\n").unwrap();
        std::fs::write(ws.join("d").join("f.txt"), "in the tree\n").unwrap();
        no_gc(dir.path(), &ws);
        let store = store(dir.path(), None);
        store.snapshot("s1", &ws, &options(), Some("m1")).await;

        // The turn changes a plain file and turns `d` into a symlink out
        // of the workspace.
        std::fs::write(ws.join("a.txt"), "two\n").unwrap();
        std::fs::remove_dir_all(ws.join("d")).unwrap();
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("leak.txt"), "elsewhere\n").unwrap();
        std::os::unix::fs::symlink(&outside, ws.join("d")).unwrap();

        // The whole restore used to die on the path under the symlink;
        // then it skipped it, which left the workspace with neither the
        // link nor the file. The link goes — it was made after the tree —
        // and the tree's directory comes back in its place.
        let report = store
            .restore("s1", &ws, &options(), "m1")
            .await
            .restored_report();
        assert_eq!(std::fs::read_to_string(ws.join("a.txt")).unwrap(), "one\n");
        assert_eq!(report.restored, ["a.txt", "d/f.txt"], "{report:?}");
        assert_eq!(report.removed, ["d"], "{report:?}");
        assert!(report.skipped.is_empty(), "{report:?}");
        assert!(
            !std::fs::symlink_metadata(ws.join("d"))
                .unwrap()
                .is_symlink(),
            "d is a directory again, not a link"
        );
        assert_eq!(
            std::fs::read_to_string(ws.join("d").join("f.txt")).unwrap(),
            "in the tree\n",
            "the file under the former link comes back at its snapshot content"
        );
        assert_eq!(
            std::fs::read_to_string(outside.join("leak.txt")).unwrap(),
            "elsewhere\n",
            "nothing behind the symlink is touched"
        );
    }

    /// A symlink the restore may not remove — an ignore rule now covers
    /// it — keeps its paths skipped: nothing is written through it.
    #[tokio::test]
    async fn a_symlinked_parent_that_stays_keeps_its_paths_skipped() {
        let dir = TestDir::new();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(ws.join("d")).unwrap();
        std::fs::write(ws.join("d").join("f.txt"), "in the tree\n").unwrap();
        no_gc(dir.path(), &ws);
        let store = store(dir.path(), None);
        store.snapshot("s1", &ws, &options(), Some("m1")).await;

        std::fs::remove_dir_all(ws.join("d")).unwrap();
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, ws.join("d")).unwrap();
        // The link is ignored now, so the removal pass leaves it alone and
        // the second pass still cannot reach the file under it.
        std::fs::write(ws.join(".gitignore"), "/d\n").unwrap();

        let report = store
            .restore("s1", &ws, &options(), "m1")
            .await
            .restored_report();
        assert!(
            report.skipped.iter().any(|(path, reason)| path == "d/f.txt"
                && reason == "a parent directory is a symlink or a file"),
            "{report:?}"
        );
        assert!(
            std::fs::symlink_metadata(ws.join("d"))
                .unwrap()
                .is_symlink(),
            "the ignored link stays a link"
        );
        assert!(
            !outside.join("f.txt").exists(),
            "nothing is written through the link"
        );
    }

    #[tokio::test]
    async fn env_and_out_directories_are_snapshotted() {
        let dir = TestDir::new();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(ws.join("terraform").join("env").join("prod")).unwrap();
        std::fs::create_dir_all(ws.join("deep").join("out")).unwrap();
        std::fs::create_dir_all(ws.join("env")).unwrap();
        std::fs::write(
            ws.join("terraform")
                .join("env")
                .join("prod")
                .join("main.tf"),
            "terraform\n",
        )
        .unwrap();
        std::fs::write(ws.join("deep").join("out").join("gen.cs"), "compiled\n").unwrap();
        std::fs::write(ws.join("env").join("stage.tf"), "root env\n").unwrap();
        no_gc(dir.path(), &ws);
        let store = store(dir.path(), None);
        store.snapshot("s1", &ws, &options(), Some("m1")).await;

        // The turn changes the nested files and deletes the root env/'s.
        std::fs::write(
            ws.join("terraform")
                .join("env")
                .join("prod")
                .join("main.tf"),
            "changed\n",
        )
        .unwrap();
        std::fs::write(ws.join("deep").join("out").join("gen.cs"), "changed\n").unwrap();
        std::fs::remove_file(ws.join("env").join("stage.tf")).unwrap();
        let report = store
            .restore("s1", &ws, &options(), "m1")
            .await
            .restored_report();
        assert!(
            report
                .restored
                .contains(&"terraform/env/prod/main.tf".to_string()),
            "a nested env/ holds real files: {report:?}"
        );
        assert!(
            report.restored.contains(&"deep/out/gen.cs".to_string()),
            "a nested out/ holds real files: {report:?}"
        );
        assert_eq!(
            std::fs::read_to_string(ws.join("env").join("stage.tf")).unwrap(),
            "root env\n",
            "a root env/ holds real files too: {report:?}"
        );
        assert!(
            report.skipped.is_empty(),
            "the nested files were snapshotted, not skipped: {report:?}"
        );
        assert_eq!(
            std::fs::read_to_string(
                ws.join("terraform")
                    .join("env")
                    .join("prod")
                    .join("main.tf")
            )
            .unwrap(),
            "terraform\n"
        );
    }

    /// A dotfiles repository at `$HOME` (`~/.git`, `~/.gitignore` saying
    /// `*`) is not the enclosing repository of every workspace under home:
    /// the discovery stops at the ceiling, and a restore does not turn
    /// into one long list of skips.
    #[tokio::test]
    async fn a_dotfiles_home_repository_is_not_the_enclosing_one() {
        let dir = TestDir::new();
        let home = dir.path().join("home");
        let ws = home.join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.txt"), "one\n").unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(&home)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_SYSTEM", "/dev/null")
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {out:?}");
        };
        git(&["init", "-q"]);
        std::fs::write(home.join(".gitignore"), "*\n").unwrap();
        no_gc(dir.path(), &ws);
        let store = store(dir.path(), Some(home.clone()));
        store.snapshot("s1", &ws, &options(), Some("m1")).await;

        std::fs::write(ws.join("a.txt"), "two\n").unwrap();
        std::fs::write(ws.join("b.txt"), "added\n").unwrap();
        let report = store
            .restore("s1", &ws, &options(), "m1")
            .await
            .restored_report();
        assert!(
            report.skipped.is_empty(),
            "the dotfiles rules do not reach into the workspace: {report:?}"
        );
        assert_eq!(report.removed, ["b.txt"], "{report:?}");
        assert_eq!(std::fs::read_to_string(ws.join("a.txt")).unwrap(), "one\n");
    }

    #[tokio::test]
    async fn never_touches_the_workspace_own_git() {
        let dir = TestDir::new();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("tracked.txt"), "one\n").unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(&ws)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_SYSTEM", "/dev/null")
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {out:?}");
        };
        git(&["init", "-q"]);
        git(&["add", "tracked.txt"]);
        git(&[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-qm",
            "one",
        ]);
        let index_before = std::fs::read(ws.join(".git").join("index")).unwrap();
        let head_before = std::fs::read(ws.join(".git").join("HEAD")).unwrap();
        no_gc(dir.path(), &ws);
        let store = store(dir.path(), None);
        store.snapshot("s1", &ws, &options(), Some("m1")).await;

        std::fs::write(ws.join("tracked.txt"), "two\n").unwrap();
        std::fs::write(ws.join("untracked.txt"), "two\n").unwrap();
        let report = store
            .restore("s1", &ws, &options(), "m1")
            .await
            .restored_report();
        assert_eq!(report.restored, ["tracked.txt"]);
        assert_eq!(report.removed, ["untracked.txt"]);
        assert_eq!(
            std::fs::read_to_string(ws.join("tracked.txt")).unwrap(),
            "one\n"
        );
        assert_eq!(
            std::fs::read(ws.join(".git").join("index")).unwrap(),
            index_before,
            "the workspace's own index is byte-identical"
        );
        assert_eq!(
            std::fs::read(ws.join(".git").join("HEAD")).unwrap(),
            head_before
        );
    }

    #[tokio::test]
    async fn refuses_the_home_directory_and_says_it_once() {
        let dir = TestDir::new();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let store = store(dir.path(), Some(ws.clone()));

        let status = store.snapshot("s1", &ws, &options(), Some("m1")).await;
        let SnapshotStatus::Refused { reason } = status else {
            panic!("the home directory is refused: {status:?}");
        };
        assert!(reason.contains("home directory"), "{reason}");

        // The refusal is remembered: the next call does not look again.
        let status = store.snapshot("s1", &ws, &options(), Some("m2")).await;
        assert_eq!(
            status,
            SnapshotStatus::Refused { reason },
            "the refusal is sticky"
        );
        assert!(marker(dir.path(), &ws, "refused").exists());
        assert!(!store.told_refusal("s1"), "the first call is not yet told");
        assert!(store.told_refusal("s1"), "the second is");
        // A restore in a refused workspace has nothing to restore.
        assert!(matches!(
            store.restore("s1", &ws, &options(), "m1").await,
            RestoreOutcome::Unavailable(_)
        ));
    }

    #[tokio::test]
    async fn refuses_a_workspace_that_holds_home() {
        let dir = TestDir::new();
        let home = dir.path().join("home");
        std::fs::create_dir_all(home.join("work")).unwrap();
        // `$HOME` reached through a symlink, as a desktop session has it.
        std::os::unix::fs::symlink(&home, dir.path().join("home-link")).unwrap();
        let store = store(dir.path(), Some(dir.path().join("home-link")));

        let status = store.snapshot("s1", &home, &options(), Some("m1")).await;
        let SnapshotStatus::Refused { reason } = status else {
            panic!("the home directory is refused: {status:?}");
        };
        assert!(reason.contains("home directory"), "{reason}");

        // A workspace above it holds the home directory and is refused too.
        let status = store.snapshot("s2", dir.path(), &options(), None).await;
        let SnapshotStatus::Refused { reason } = status else {
            panic!("a workspace over home is refused: {status:?}");
        };
        assert!(reason.contains("holds the home"), "{reason}");
    }

    #[tokio::test]
    async fn refuses_a_workspace_over_the_file_limit() {
        let dir = TestDir::new();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        for n in 0..3 {
            std::fs::write(ws.join(format!("f{n}.txt")), "x\n").unwrap();
        }
        let mut opts = options();
        opts.max_files = 2;
        let store = store(dir.path(), None);
        let status = store.snapshot("s1", &ws, &opts, Some("m1")).await;
        let SnapshotStatus::Refused { reason } = status else {
            panic!("an oversized workspace is refused: {status:?}");
        };
        assert!(reason.contains("max_files"), "{reason}");
        // Nothing was snapshotted: no chain, and the picker's answer —
        // asked beside the chain — says why.
        match store.chain_state("s1", &ws).await {
            ChainState::Empty => {}
            other => panic!("a refused workspace has no chain: {other:?}"),
        }
        let why = store.refusal_of(&ws, &opts).expect("the refusal stands");
        assert!(why.contains("max_files"), "{why}");
    }

    #[tokio::test]
    async fn refuses_the_filesystem_root() {
        let dir = TestDir::new();
        let store = store(dir.path(), None);
        let status = store.snapshot("s1", Path::new("/"), &options(), None).await;
        assert!(matches!(status, SnapshotStatus::Refused { .. }));
    }

    #[tokio::test]
    async fn restore_before_any_snapshot_says_so() {
        let dir = TestDir::new();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.txt"), "one\n").unwrap();
        let store = store(dir.path(), None);
        match store.restore("s1", &ws, &options(), "m1").await {
            RestoreOutcome::Unavailable(reason) => {
                assert!(reason.contains("no file snapshots"), "{reason}");
            }
            other => panic!("nothing to restore: {other:?}"),
        }
    }

    #[tokio::test]
    async fn round_trips_a_non_utf8_name() {
        let dir = TestDir::new();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let odd = OsStr::from_bytes(b"bad\xffname-\xe2\x82.txt");
        std::fs::write(ws.join(odd), "odd one\n").unwrap();
        std::fs::write(ws.join("a.txt"), "one\n").unwrap();
        no_gc(dir.path(), &ws);
        let store = store(dir.path(), None);
        store.snapshot("s1", &ws, &options(), Some("m1")).await;

        std::fs::remove_file(ws.join(odd)).unwrap();
        std::fs::write(ws.join("a.txt"), "changed\n").unwrap();
        let report = store
            .restore("s1", &ws, &options(), "m1")
            .await
            .restored_report();
        assert_eq!(std::fs::read(ws.join(odd)).unwrap(), b"odd one\n");
        assert_eq!(std::fs::read_to_string(ws.join("a.txt")).unwrap(), "one\n");
        assert_eq!(report.restored.len(), 2, "{report:?}");
    }

    #[tokio::test]
    async fn dropping_a_session_frees_its_chain() {
        let dir = TestDir::new();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.txt"), "one\n").unwrap();
        no_gc(dir.path(), &ws);
        let store = store(dir.path(), None);
        store.snapshot("s1", &ws, &options(), Some("m1")).await;
        assert!(matches!(
            store.chain_state("s1", &ws).await,
            ChainState::Chain(_)
        ));
        store.drop_session(&ws, "s1").await;
        assert!(matches!(
            store.chain_state("s1", &ws).await,
            ChainState::Empty
        ));
    }

    #[tokio::test]
    async fn does_not_collect_early() {
        let dir = TestDir::new();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.txt"), "one\n").unwrap();
        let store = store(dir.path(), None);
        // The repo is born now, and the gc marker has never been written.
        for n in 0..12 {
            store
                .snapshot("s1", &ws, &options(), Some(&format!("m{n}")))
                .await;
        }
        assert!(
            !marker(dir.path(), &ws, "gc").exists(),
            "no collection within the repo's first hour"
        );

        // Old enough to collect, but short of the snapshot count. The count
        // is per repo, so the marker starts this run from zero.
        // An old birth (not 0, which the store reads as unknown).
        std::fs::write(marker(dir.path(), &ws, "born"), "1\n").unwrap();
        std::fs::remove_file(marker(dir.path(), &ws, "count")).unwrap();
        for n in 0..9 {
            store
                .snapshot("s1", &ws, &options(), Some(&format!("l{n}")))
                .await;
        }
        assert!(
            !marker(dir.path(), &ws, "gc").exists(),
            "no collection while the repo holds fewer than ten snapshots"
        );
        // The tenth brings the repo to ten snapshots and collects.
        store.snapshot("s1", &ws, &options(), Some("l9")).await;
        assert!(marker(dir.path(), &ws, "gc").exists(), "the tenth collects");
        // The gc runs in the background. Let it end before `dir` goes.
        store.finish_collections().await;
    }

    #[tokio::test]
    async fn a_snapshot_does_not_wait_for_the_gc() {
        let dir = TestDir::new();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.txt"), "one\n").unwrap();
        let store = store(dir.path(), None);
        let shadow = shadow_of(dir.path(), &ws);
        // A repo past its first hour and tenth snapshot, with no collection
        // on record: the next snapshot starts one, in the background.
        for n in 0..10 {
            store
                .snapshot("s1", &ws, &options(), Some(&format!("m{n}")))
                .await;
        }
        // An old birth (not 0, which the store reads as unknown).
        std::fs::write(marker(dir.path(), &ws, "born"), "1\n").unwrap();
        let taken = store.snapshot("s1", &ws, &options(), Some("m10")).await;
        assert!(matches!(taken, SnapshotStatus::Taken { .. }), "{taken:?}");
        assert!(marker(dir.path(), &ws, "gc").exists(), "the gc started");

        // The repo's serial lock is free the moment the snapshot returned:
        // the collection holds nothing a turn would wait behind.
        let serial = store.lock_for(&shadow);
        assert!(
            serial.try_lock().is_ok(),
            "the background gc does not hold the repo's lock"
        );
        let taken = store.snapshot("s1", &ws, &options(), Some("m11")).await;
        assert!(matches!(taken, SnapshotStatus::Taken { .. }), "{taken:?}");
        // The gc runs in the background. Let it end before `dir` goes.
        store.finish_collections().await;
    }

    /// The report of a restore that must have happened.
    trait RestoredReport {
        fn restored_report(self) -> RestoreReport;
    }

    impl RestoredReport for RestoreOutcome {
        fn restored_report(self) -> RestoreReport {
            match self {
                RestoreOutcome::Restored(report) => report,
                other => panic!("restore did not happen: {other:?}"),
            }
        }
    }
    /// An isolated child's workspace: the spawn pins the parent's snapshot
    /// tree as a base commit, the copy is a detached worktree of the shadow
    /// repo, the child's changes are listed against the base, and the
    /// removal takes worktree and ref with it. The parent's own `.git`, and
    /// the parent's tree, stay exactly as they were.
    #[tokio::test]
    async fn an_agent_worktree_is_pinned_checked_out_diffed_and_removed() {
        let dir = TestDir::new();
        let root = dir.path().join("root");
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.txt"), "one\n").unwrap();
        std::fs::write(ws.join("gone.txt"), "gone\n").unwrap();
        // A real git repository, as the parent's workspace may be one: the
        // shadow never enters it.
        std::fs::write(ws.join("committed.txt"), "committed\n").unwrap();
        let user_git = ws.join(".git");
        {
            let out = std::process::Command::new("git")
                .arg("init")
                .arg("-q")
                .arg(&ws)
                .output()
                .expect("git init");
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        let git_before = tree_digest(&user_git);

        let snapshots = store(&root, None);
        let base = snapshots
            .agent_base("parent", "child", &ws, &options())
            .await
            .expect("the base commit");
        let base = base.commit;
        assert_eq!(base.len(), 40, "{base}");
        assert_eq!(
            tree_digest(&user_git),
            git_before,
            "the user's .git changed"
        );

        // The ref pins the commit, and it survives a gc's prune.
        let shadow = shadow_of(&root, &ws);
        let refs = snapshots
            .git_dir(&shadow, &["for-each-ref", "refs/rb/agents/"])
            .await
            .unwrap()
            .stdout
            .text();
        assert!(refs.contains("refs/rb/agents/child"), "{refs}");

        require_worktrees(&snapshots).await;
        let wt = dir.path().join("child-ws");
        snapshots.worktree_add(&ws, &wt, &base).await.expect("add");
        assert_eq!(std::fs::read_to_string(wt.join("a.txt")).unwrap(), "one\n");
        // The copy's `.git` is the worktree file, not a repository.
        assert!(wt.join(".git").is_file());

        std::fs::write(wt.join("a.txt"), "one\ntwo\n").unwrap();
        std::fs::write(wt.join("new.txt"), "new\n").unwrap();
        std::fs::remove_file(wt.join("gone.txt")).unwrap();
        let changes = snapshots
            .worktree_changes(&shadow, &wt, &base)
            .await
            .expect("changes");
        assert_eq!(
            changes.files,
            vec![
                FileChange {
                    path: "a.txt".to_string(),
                    status: "modified",
                    added: Some(1),
                    removed: Some(0),
                    mode_changed: false,
                },
                FileChange {
                    path: "gone.txt".to_string(),
                    status: "removed",
                    added: Some(0),
                    removed: Some(1),
                    mode_changed: false,
                },
                FileChange {
                    path: "new.txt".to_string(),
                    status: "added",
                    added: Some(1),
                    removed: Some(0),
                    mode_changed: false,
                },
            ],
            "{changes:?}"
        );
        assert!(changes.skipped.is_empty(), "{changes:?}");
        assert_eq!(changes.blobs.len(), 2, "{changes:?}");
        // The parent's real tree and its .git are untouched by it all.
        assert_eq!(std::fs::read_to_string(ws.join("a.txt")).unwrap(), "one\n");
        assert!(ws.join("gone.txt").exists());
        assert!(!ws.join("new.txt").exists());
        assert_eq!(tree_digest(&user_git), git_before);

        snapshots.worktree_remove(&ws, &wt).await.expect("remove");
        assert!(!wt.exists());
        assert!(!worktree_admin(&shadow, &wt).exists());
        snapshots.unpin_agent_base(&ws, "child").await.unwrap();
        let refs = snapshots
            .git_dir(&shadow, &["for-each-ref", "refs/rb/agents/"])
            .await
            .unwrap()
            .stdout
            .text();
        assert!(!refs.contains("refs/rb/agents/child"), "{refs}");
    }

    /// A conflict on a path git would quote — non-ASCII, a tab, a newline —
    /// is still a conflict: the merge's answer comes NUL apart, so the path
    /// matches the asked path it is. Line-based parsing read git's quoted
    /// form (`"caf\303\251.txt"`), missed the conflict and applied it: the
    /// restore wrote the merge's markers straight into the workspace file.
    #[tokio::test]
    async fn an_apply_names_a_conflict_on_a_path_git_would_quote() {
        let dir = TestDir::new();
        let root = dir.path().join("root");
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let hostile = ["café.txt", "tab\tname.txt", "nl\nname.txt"];
        for name in &hostile {
            std::fs::write(ws.join(name), "line\n").unwrap();
        }
        let snapshots = store(&root, None);
        let base = snapshots
            .agent_base("parent", "child", &ws, &options())
            .await
            .expect("the base commit")
            .commit;
        require_worktrees(&snapshots).await;
        let shadow = shadow_of(&root, &ws);
        let wt = dir.path().join("child-ws");
        snapshots.worktree_add(&ws, &wt, &base).await.expect("add");
        // Both sides edit every path, differently: no merge settles them.
        for name in &hostile {
            std::fs::write(wt.join(name), "child line\n").unwrap();
            std::fs::write(ws.join(name), "parent line\n").unwrap();
        }
        let mut asked: Vec<String> = hostile.iter().map(|name| name.to_string()).collect();
        asked.sort();
        let outcome = snapshots
            .worktree_apply(
                "parent",
                &ws,
                &options(),
                &WorktreeChild {
                    shadow: shadow.clone(),
                    dir: wt.clone(),
                    base: base.clone(),
                },
                &asked,
                &HashMap::new(),
            )
            .await;
        match outcome {
            ApplyOutcome::Conflicted { mut conflicts } => {
                conflicts.sort();
                assert_eq!(conflicts, asked);
            }
            other => panic!("the hostile names conflict: {other:?}"),
        }
        // Nothing was applied: every workspace file holds the parent's own
        // text, not the merge's markers.
        for name in &hostile {
            assert_eq!(
                std::fs::read_to_string(ws.join(name)).unwrap(),
                "parent line\n",
                "{} keeps the parent's text",
                name.escape_debug()
            );
        }
    }

    /// A path the workspace changed under since the tree a merge judged is
    /// not that merge's to write over: `paths_changed_since` names it, so
    /// the apply reports a conflict and writes nothing for the path. A
    /// path the tree never had counts as changed the moment anything sits
    /// at it, since the diff cannot see an untracked file.
    #[tokio::test]
    async fn a_path_changed_under_the_apply_is_named_not_written_over() {
        let dir = TestDir::new();
        let root = dir.path().join("root");
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.txt"), "one\n").unwrap();
        std::fs::write(ws.join("b.txt"), "one\n").unwrap();
        let snapshots = store(&root, None);
        let taken = match snapshots.snapshot_tree("s", &ws, &options(), None).await {
            Ok(taken) => taken.tree,
            Err(TakeFailed::Refused(reason)) | Err(TakeFailed::Failed(reason)) => {
                panic!("taken: {reason}")
            }
        };
        let shadow = shadow_of(&root, &ws);
        let path = |name: &str| name.as_bytes().to_vec();
        let absent = HashSet::from([path("new.txt")]);
        // The edit between the snapshot and the write: an edit of a path
        // the tree holds, and a new file sitting at a path it does not.
        std::fs::write(ws.join("a.txt"), "an edit under the apply\n").unwrap();
        std::fs::write(ws.join("new.txt"), "never in the tree\n").unwrap();
        let changed = snapshots
            .paths_changed_since(
                &shadow,
                &ws,
                &taken,
                &[path("a.txt"), path("b.txt"), path("new.txt")],
                &absent,
            )
            .await
            .expect("changed");
        assert_eq!(
            changed,
            vec!["a.txt".to_string(), "new.txt".to_string()],
            "the edited path and the occupied new one are named"
        );
        // An added path nothing sits at is not a change under the apply.
        std::fs::remove_file(ws.join("new.txt")).unwrap();
        let changed = snapshots
            .paths_changed_since(
                &shadow,
                &ws,
                &taken,
                &[path("a.txt"), path("b.txt"), path("new.txt")],
                &absent,
            )
            .await
            .expect("changed");
        assert_eq!(
            changed,
            vec!["a.txt".to_string()],
            "the untouched paths are not named"
        );
    }

    /// The check a changed-under path is named by runs inside the restore,
    /// right before the write — not before the merge's git calls, where an
    /// edit landing in between was lost. The restore is called the way an
    /// apply calls it: a tree the merge judged, a target with the merged
    /// answer, and the workspace edited under the apply after the judged
    /// side was taken. Nothing of the path is written or removed, and the
    /// report says why.
    #[tokio::test]
    async fn an_edit_between_the_merge_and_the_write_is_refused_by_the_restore() {
        let dir = TestDir::new();
        let root = dir.path().join("root");
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.txt"), "one\n").unwrap();
        no_gc(dir.path(), &ws);
        let snapshots = store(&root, None);
        // The side the merge judged: the workspace as the apply found it.
        let judged = match snapshots.snapshot_tree("s", &ws, &options(), None).await {
            Ok(taken) => taken.tree,
            Err(TakeFailed::Refused(reason)) | Err(TakeFailed::Failed(reason)) => {
                panic!("taken: {reason}")
            }
        };
        // The merged answer the apply would write, staged as the restore's
        // target: a.txt holds it, and made.txt is not in it, so the
        // restore's diff alone would write one and remove the other.
        std::fs::write(ws.join("a.txt"), "the merged answer\n").unwrap();
        let target = match snapshots.snapshot_tree("s", &ws, &options(), None).await {
            Ok(taken) => taken.tree,
            Err(TakeFailed::Refused(reason)) | Err(TakeFailed::Failed(reason)) => {
                panic!("taken: {reason}")
            }
        };
        // The edit under the apply, after the side the merge judged was
        // taken: the user rewrote the path the apply was about to write,
        // and remade one it was about to remove (staged, so the restore's
        // diff sees it as a removal of its own).
        std::fs::write(ws.join("made.txt"), "remade by the user\n").unwrap();
        snapshots
            .git(&shadow_of(&root, &ws), &ws, &["add", "-A"], None)
            .await
            .expect("staged");
        std::fs::write(ws.join("a.txt"), "the user's edit under the apply\n").unwrap();
        let only = HashSet::from([b"a.txt".to_vec(), b"made.txt".to_vec()]);
        let absent = HashSet::from([b"made.txt".to_vec()]);
        let report = match snapshots
            .restore_chain(RestoreCall {
                session_id: "s",
                workspace: &ws,
                shadow: &shadow_of(&root, &ws),
                options: &options(),
                target: &target,
                push_current: false,
                only: Some(&only),
                judged: Some((&judged, &absent)),
            })
            .await
        {
            RestoreOutcome::Restored(report) => report,
            other => panic!("restore did not happen: {other:?}"),
        };
        assert_eq!(
            std::fs::read_to_string(ws.join("a.txt")).unwrap(),
            "the user's edit under the apply\n",
            "the edited path was not written over"
        );
        assert_eq!(
            std::fs::read_to_string(ws.join("made.txt")).unwrap(),
            "remade by the user\n",
            "the remade path was not removed"
        );
        assert_eq!(
            report.skipped,
            [
                ("a.txt".to_string(), CHANGED_DURING_APPLY.to_string()),
                ("made.txt".to_string(), CHANGED_DURING_APPLY.to_string()),
            ],
            "{report:?}"
        );
        assert!(report.restored.is_empty(), "{report:?}");
        assert!(report.removed.is_empty(), "{report:?}");
    }

    /// An apply writes the paths it was asked for and no other: the restore
    /// is restricted to them, so a concurrent edit of an unasked path —
    /// which the apply's own snapshot judged a moment earlier — survives
    /// a hundred applies with a writer thread running against it. Before
    /// the restriction each apply wrote the whole target tree back and
    /// took such an edit away.
    #[tokio::test]
    async fn an_apply_never_takes_back_a_concurrent_edit_of_an_unasked_path() {
        let dir = TestDir::new();
        let root = dir.path().join("root");
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        // `b.txt` keeps one fixed length, so the writer overwrites it in
        // place: a truncating write is a torn read for the snapshot's
        // `git add`, which would fail the apply for reasons not under test.
        std::fs::write(ws.join("b.txt"), format!("b{:058}\n", 0)).unwrap();
        const COUNT: usize = 100;
        let names: Vec<String> = (1..=COUNT).map(|i| format!("c{i:03}.txt")).collect();
        for name in &names {
            std::fs::write(ws.join(name), "base\n").unwrap();
        }
        let snapshots = store(&root, None);
        let base = snapshots
            .agent_base("parent", "child", &ws, &options())
            .await
            .expect("the base commit")
            .commit;
        require_worktrees(&snapshots).await;
        let shadow = shadow_of(&root, &ws);
        let wt = dir.path().join("child-ws");
        snapshots.worktree_add(&ws, &wt, &base).await.expect("add");
        for (i, name) in names.iter().enumerate() {
            std::fs::write(wt.join(name), format!("child {}\n", i + 1)).unwrap();
        }
        // A writer thread editing an unasked path for the whole run: the
        // window between an apply's snapshot and its restore is where the
        // old code took the edit away.
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let last = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let writer = {
            let (ws, stop, last) = (ws.clone(), stop.clone(), last.clone());
            std::thread::spawn(move || {
                use std::os::unix::fs::FileExt;
                let file = std::fs::OpenOptions::new()
                    .write(true)
                    .open(ws.join("b.txt"))
                    .expect("open b.txt");
                let mut n = 0usize;
                while !stop.load(std::sync::atomic::Ordering::SeqCst) {
                    n += 1;
                    file.write_all_at(format!("b{n:058}\n").as_bytes(), 0)
                        .expect("write b.txt");
                    last.store(n, std::sync::atomic::Ordering::SeqCst);
                    #[expect(
                        clippy::disallowed_methods,
                        reason = "ratchet: a test sleeps instead of waiting on a signal"
                    )]
                    std::thread::sleep(std::time::Duration::from_micros(400));
                }
            })
        };
        for (i, name) in names.iter().enumerate() {
            let outcome = snapshots
                .worktree_apply(
                    "parent",
                    &ws,
                    &options(),
                    &WorktreeChild {
                        shadow: shadow.clone(),
                        dir: wt.clone(),
                        base: base.clone(),
                    },
                    std::slice::from_ref(name),
                    &HashMap::new(),
                )
                .await;
            match outcome {
                ApplyOutcome::Applied {
                    restored,
                    removed,
                    skipped,
                    during,
                    ..
                } => {
                    assert_eq!(restored, vec![name.clone()], "apply {}", i + 1);
                    assert!(removed.is_empty(), "apply {}: {removed:?}", i + 1);
                    assert!(skipped.is_empty(), "apply {}: {skipped:?}", i + 1);
                    assert!(during.is_empty(), "apply {}: {during:?}", i + 1);
                }
                other => panic!("apply {} of {name}: {other:?}", i + 1),
            }
        }
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        writer.join().unwrap();
        // The last write is what the workspace holds: no apply wrote the
        // snapshot's older copy of b.txt over it.
        let n = last.load(std::sync::atomic::Ordering::SeqCst);
        assert!(n > 0, "the writer never wrote");
        assert_eq!(
            std::fs::read_to_string(ws.join("b.txt")).unwrap(),
            format!("b{n:058}\n"),
            "the concurrent edit of the unasked path survived every apply"
        );
        assert_eq!(
            std::fs::read_to_string(ws.join(names[0].as_str())).unwrap(),
            "child 1\n",
            "the first asked path did come through"
        );
    }

    /// A path an earlier apply wrote and the workspace still holds as it
    /// left it is that apply's own to write again: told what the copy held
    /// when the path went (`held_before`), the merge takes a resumed
    /// child's re-edit instead of conflicting with its own earlier answer.
    #[tokio::test]
    async fn an_apply_takes_a_re_edit_of_a_path_an_earlier_apply_wrote() {
        let dir = TestDir::new();
        let root = dir.path().join("root");
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.txt"), "one\n").unwrap();
        let snapshots = store(&root, None);
        let base = snapshots
            .agent_base("parent", "child", &ws, &options())
            .await
            .expect("the base commit")
            .commit;
        require_worktrees(&snapshots).await;
        let shadow = shadow_of(&root, &ws);
        let wt = dir.path().join("child-ws");
        snapshots.worktree_add(&ws, &wt, &base).await.expect("add");
        std::fs::write(wt.join("a.txt"), "child one\n").unwrap();
        let held = snapshots
            .worktree_changes(&shadow, &wt, &base)
            .await
            .expect("changes")
            .blobs;
        let outcome = snapshots
            .worktree_apply(
                "parent",
                &ws,
                &options(),
                &WorktreeChild {
                    shadow: shadow.clone(),
                    dir: wt.clone(),
                    base: base.clone(),
                },
                &["a.txt".to_string()],
                &HashMap::new(),
            )
            .await;
        assert!(
            matches!(outcome, ApplyOutcome::Applied { .. }),
            "the first apply goes through: {outcome:?}"
        );
        assert_eq!(
            std::fs::read_to_string(ws.join("a.txt")).unwrap(),
            "child one\n"
        );
        // The child resumes and edits its file again.
        std::fs::write(wt.join("a.txt"), "child two\n").unwrap();
        // Without what the earlier apply wrote, the merge sees its own
        // earlier answer as the parent's edit and refuses.
        let outcome = snapshots
            .worktree_apply(
                "parent",
                &ws,
                &options(),
                &WorktreeChild {
                    shadow: shadow.clone(),
                    dir: wt.clone(),
                    base: base.clone(),
                },
                &["a.txt".to_string()],
                &HashMap::new(),
            )
            .await;
        match outcome {
            ApplyOutcome::Conflicted { conflicts } => {
                assert_eq!(conflicts, ["a.txt".to_string()]);
            }
            other => panic!("the re-edit conflicts with the applied state: {other:?}"),
        }
        assert_eq!(
            std::fs::read_to_string(ws.join("a.txt")).unwrap(),
            "child one\n",
            "the conflicted apply wrote nothing"
        );
        // With it, the path is the earlier apply's own and the re-edit
        // comes over.
        let outcome = snapshots
            .worktree_apply(
                "parent",
                &ws,
                &options(),
                &WorktreeChild {
                    shadow: shadow.clone(),
                    dir: wt.clone(),
                    base: base.clone(),
                },
                &["a.txt".to_string()],
                &held
                    .iter()
                    .map(|(path, blob)| (path.clone(), Some(blob.clone())))
                    .collect::<HashMap<String, Option<String>>>(),
            )
            .await;
        match outcome {
            ApplyOutcome::Applied {
                restored,
                removed,
                skipped,
                during,
                ..
            } => {
                assert_eq!(restored, ["a.txt".to_string()]);
                assert!(removed.is_empty(), "{removed:?}");
                assert!(skipped.is_empty(), "{skipped:?}");
                assert!(during.is_empty(), "{during:?}");
            }
            other => panic!("the re-edit of an applied path comes over: {other:?}"),
        }
        assert_eq!(
            std::fs::read_to_string(ws.join("a.txt")).unwrap(),
            "child two\n",
            "the re-edit was written"
        );
    }

    /// A path the user changed after an earlier apply wrote it is not that
    /// apply's own anymore: the re-edit conflicts with the user's edit and
    /// nothing is written, exactly as an edit of a path no apply ever
    /// touched would.
    #[tokio::test]
    async fn a_user_edit_of_an_applied_path_still_conflicts_with_a_re_edit() {
        let dir = TestDir::new();
        let root = dir.path().join("root");
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.txt"), "one\n").unwrap();
        let snapshots = store(&root, None);
        let base = snapshots
            .agent_base("parent", "child", &ws, &options())
            .await
            .expect("the base commit")
            .commit;
        require_worktrees(&snapshots).await;
        let shadow = shadow_of(&root, &ws);
        let wt = dir.path().join("child-ws");
        snapshots.worktree_add(&ws, &wt, &base).await.expect("add");
        std::fs::write(wt.join("a.txt"), "child one\n").unwrap();
        let held = snapshots
            .worktree_changes(&shadow, &wt, &base)
            .await
            .expect("changes")
            .blobs;
        let outcome = snapshots
            .worktree_apply(
                "parent",
                &ws,
                &options(),
                &WorktreeChild {
                    shadow: shadow.clone(),
                    dir: wt.clone(),
                    base: base.clone(),
                },
                &["a.txt".to_string()],
                &HashMap::new(),
            )
            .await;
        assert!(
            matches!(outcome, ApplyOutcome::Applied { .. }),
            "the first apply goes through: {outcome:?}"
        );
        // The user edits the applied path; the child resumes and re-edits
        // its own copy.
        std::fs::write(ws.join("a.txt"), "user one\n").unwrap();
        std::fs::write(wt.join("a.txt"), "child two\n").unwrap();
        let outcome = snapshots
            .worktree_apply(
                "parent",
                &ws,
                &options(),
                &WorktreeChild {
                    shadow: shadow.clone(),
                    dir: wt.clone(),
                    base: base.clone(),
                },
                &["a.txt".to_string()],
                &held
                    .iter()
                    .map(|(path, blob)| (path.clone(), Some(blob.clone())))
                    .collect::<HashMap<String, Option<String>>>(),
            )
            .await;
        match outcome {
            ApplyOutcome::Conflicted { conflicts } => {
                assert_eq!(conflicts, ["a.txt".to_string()]);
            }
            other => panic!("the user's edit conflicts with the re-edit: {other:?}"),
        }
        assert_eq!(
            std::fs::read_to_string(ws.join("a.txt")).unwrap(),
            "user one\n",
            "the user's edit stands"
        );
    }

    /// A rename is a delete and an add, never a silent move of the
    /// parent's edit into the renamed file: rename detection carried the
    /// parent's edit of `a.txt` into the merged `b.txt`, so asking for
    /// `a.txt` alone applied the deletion while the edit was written
    /// nowhere — neither file was left in the workspace. With rename
    /// detection off, the parent's edit makes the from-path a conflict the
    /// apply names instead.
    #[tokio::test]
    async fn a_partial_apply_of_a_rename_refuses_instead_of_deleting_the_parents_edit() {
        let dir = TestDir::new();
        let root = dir.path().join("root");
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.txt"), "one\ntwo\n").unwrap();
        let snapshots = store(&root, None);
        let base = snapshots
            .agent_base("parent", "child", &ws, &options())
            .await
            .expect("the base commit")
            .commit;
        require_worktrees(&snapshots).await;
        let shadow = shadow_of(&root, &ws);
        let wt = dir.path().join("child-ws");
        snapshots.worktree_add(&ws, &wt, &base).await.expect("add");
        // The child renames a.txt to b.txt; the parent edits a.txt.
        std::fs::remove_file(wt.join("a.txt")).unwrap();
        std::fs::write(wt.join("b.txt"), "one\ntwo\nchild\n").unwrap();
        std::fs::write(ws.join("a.txt"), "one\nPARENT\n").unwrap();
        let outcome = snapshots
            .worktree_apply(
                "parent",
                &ws,
                &options(),
                &WorktreeChild {
                    shadow: shadow.clone(),
                    dir: wt.clone(),
                    base: base.clone(),
                },
                &["a.txt".to_string()],
                &HashMap::new(),
            )
            .await;
        match outcome {
            ApplyOutcome::Conflicted { conflicts } => {
                assert_eq!(conflicts, ["a.txt".to_string()]);
            }
            other => panic!("the parent's edit conflicts with the rename: {other:?}"),
        }
        // The user's edit stands where it is; nothing was applied.
        assert_eq!(
            std::fs::read_to_string(ws.join("a.txt")).unwrap(),
            "one\nPARENT\n"
        );
        assert!(!ws.join("b.txt").exists());
    }

    /// A rename nobody raced applies whole, as the delete and the add it is
    /// with rename detection off: the from-path goes, the renamed-to path
    /// comes in with the child's content.
    #[tokio::test]
    async fn a_whole_rename_applies_as_a_delete_and_an_add() {
        let dir = TestDir::new();
        let root = dir.path().join("root");
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.txt"), "one\ntwo\n").unwrap();
        let snapshots = store(&root, None);
        let base = snapshots
            .agent_base("parent", "child", &ws, &options())
            .await
            .expect("the base commit")
            .commit;
        require_worktrees(&snapshots).await;
        let shadow = shadow_of(&root, &ws);
        let wt = dir.path().join("child-ws");
        snapshots.worktree_add(&ws, &wt, &base).await.expect("add");
        std::fs::remove_file(wt.join("a.txt")).unwrap();
        std::fs::write(wt.join("b.txt"), "one\ntwo\nchild\n").unwrap();
        let outcome = snapshots
            .worktree_apply(
                "parent",
                &ws,
                &options(),
                &WorktreeChild {
                    shadow: shadow.clone(),
                    dir: wt.clone(),
                    base: base.clone(),
                },
                &["a.txt".to_string(), "b.txt".to_string()],
                &HashMap::new(),
            )
            .await;
        match outcome {
            ApplyOutcome::Applied {
                restored,
                removed,
                skipped,
                during,
                ..
            } => {
                assert_eq!(restored, ["b.txt".to_string()]);
                assert_eq!(removed, ["a.txt".to_string()]);
                assert!(skipped.is_empty(), "{skipped:?}");
                assert!(during.is_empty(), "{during:?}");
            }
            other => panic!("the rename applies: {other:?}"),
        }
        assert!(!ws.join("a.txt").exists(), "the from-path is gone");
        assert_eq!(
            std::fs::read_to_string(ws.join("b.txt")).unwrap(),
            "one\ntwo\nchild\n"
        );
    }

    /// Tracked files under an excluded name belong in an isolated copy: the
    /// excludes keep snapshots small, not the copy incomplete. The base
    /// tree carries them, so the child can edit them and the diff collects
    /// the edit — while the shadow's own snapshots keep skipping the name.
    /// A name matches wherever it sits in the path, the way it does when
    /// the tree is taken, so a nested tracked `build/` is caught too.
    #[tokio::test]
    async fn tracked_files_under_an_excluded_name_reach_the_copy_and_its_diff() {
        let dir = TestDir::new();
        let root = dir.path().join("root");
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(ws.join("build")).unwrap();
        std::fs::create_dir_all(ws.join("src")).unwrap();
        std::fs::create_dir_all(ws.join("pkg/x/build")).unwrap();
        std::fs::write(ws.join("build/generated.rs"), "fn one() {}\n").unwrap();
        std::fs::write(ws.join("src/lib.rs"), "fn main() {}\n").unwrap();
        std::fs::write(ws.join("pkg/x/build/f"), "nested\n").unwrap();
        // A real repository that tracks the file under the excluded name.
        // No commit is needed: `git ls-files` reads the index.
        let out = std::process::Command::new("git")
            .arg("init")
            .arg("-q")
            .arg(&ws)
            .output()
            .expect("git init");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(&ws)
            .arg("add")
            .arg("-A")
            .output()
            .expect("git add");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );

        let snapshots = store(&root, None);
        require_worktrees(&snapshots).await;
        let base = snapshots
            .agent_base("parent", "child", &ws, &options())
            .await
            .expect("the base commit");
        let base = base.commit;
        let shadow = shadow_of(&root, &ws);
        let wt = dir.path().join("child-ws");
        snapshots.worktree_add(&ws, &wt, &base).await.expect("add");
        assert_eq!(
            std::fs::read_to_string(wt.join("build/generated.rs")).unwrap(),
            "fn one() {}\n",
            "the tracked file under the excluded name is in the copy"
        );
        assert_eq!(
            std::fs::read_to_string(wt.join("pkg/x/build/f")).unwrap(),
            "nested\n",
            "a tracked file under the same name deeper in the tree is too"
        );

        std::fs::write(wt.join("build/generated.rs"), "fn two() {}\n").unwrap();
        let changes = snapshots
            .worktree_changes(&shadow, &wt, &base)
            .await
            .expect("changes");
        assert_eq!(
            changes.files,
            vec![FileChange {
                path: "build/generated.rs".to_string(),
                status: "modified",
                added: Some(1),
                removed: Some(1),
                mode_changed: false,
            }],
            "{changes:?}"
        );
        assert!(changes.skipped.is_empty(), "{changes:?}");
        assert_eq!(changes.blobs.len(), 1, "{changes:?}");
        // The layering went through a scratch index: the shadow's own index
        // still holds the plain snapshot tree, which keeps the name
        // excluded, and the workspace's own repository is untouched.
        let ls_files = snapshots
            .git(&shadow, &ws, &["ls-files"], None)
            .await
            .unwrap()
            .stdout
            .text();
        assert!(!ls_files.contains("build/generated.rs"), "{ls_files}");
        assert!(ws.join(".git").is_dir());
    }

    /// The stage directories and index files a dead process left in a
    /// shadow repo are swept when the store opens: only names of exactly
    /// that shape, only directly inside a shadow repo, and nothing else in
    /// the repo touched.
    #[test]
    fn stage_leftovers_in_a_shadow_repo_are_swept_when_the_store_opens() {
        let dir = TestDir::new();
        let root = dir.path().join("snapshots");
        let shadow = root.join("a".repeat(64));
        let session = "0ea1e32-142f-4915-9b29-fc77ff599025";
        let stage = shadow.join(format!("restore-stage-{session}-7"));
        std::fs::create_dir_all(&stage).unwrap();
        std::fs::write(stage.join("a.txt"), "half a restore\n").unwrap();
        std::fs::write(shadow.join(format!("index-stage-{session}-8")), "index\n").unwrap();
        // Names of another shape stay, and so does what the repo itself
        // keeps.
        std::fs::create_dir_all(shadow.join("restore-stage-not-ours")).unwrap();
        std::fs::write(shadow.join("index-stage-1-nope"), "x\n").unwrap();
        std::fs::create_dir_all(shadow.join("objects")).unwrap();
        // A stage name outside a shadow repo is not the store's.
        let outside = root.join(format!("restore-stage-{session}-9"));
        std::fs::create_dir_all(&outside).unwrap();

        store(&root, None);

        assert!(!stage.exists(), "the stage directory is swept");
        assert!(
            !shadow.join(format!("index-stage-{session}-8")).exists(),
            "the stage index is swept"
        );
        assert!(
            shadow.join("restore-stage-not-ours").is_dir(),
            "a name of another shape stays"
        );
        assert!(
            shadow.join("index-stage-1-nope").is_file(),
            "a number of another shape stays"
        );
        assert!(shadow.join("objects").is_dir(), "the repo's own tree stays");
        assert!(outside.is_dir(), "only inside a shadow repo is swept");
    }

    /// A restore temp file (`.rb-restore-<pid>-<n>`) a crash left in the
    /// workspace never reaches a snapshot tree.
    #[tokio::test]
    async fn a_restore_temp_left_in_the_workspace_is_never_snapshotted() {
        let dir = TestDir::new();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.txt"), "one\n").unwrap();
        std::fs::write(ws.join(".rb-restore-123-4"), "half a write\n").unwrap();
        no_gc(dir.path(), &ws);
        let store = store(dir.path(), None);

        let status = store.snapshot("s1", &ws, &options(), Some("m1")).await;
        assert_eq!(status, SnapshotStatus::Taken { first: true });

        let shadow = shadow_of(dir.path(), &ws);
        let listed = store
            .git(&shadow, &ws, &["ls-files"], None)
            .await
            .unwrap()
            .stdout
            .text();
        assert_eq!(listed, "a.txt", "the temp never reaches the tree");
    }

    /// A restore sweeps the temp files a dead process left in the
    /// workspace it is about to write. A live process's stay — another
    /// restore is mid-write with them — and so does every other name of
    /// that shape.
    #[test]
    fn restore_temps_of_a_dead_process_are_swept_from_the_workspace() {
        let dir = TestDir::new();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(ws.join("sub")).unwrap();
        // A process that already exited: its pid names no live restore.
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let dead = child.id();
        child.wait().unwrap();
        std::fs::write(ws.join(format!(".rb-restore-{dead}-0")), "half\n").unwrap();
        std::fs::write(
            ws.join("sub").join(format!(".rb-restore-{dead}-1")),
            "half\n",
        )
        .unwrap();
        let link = ws.join(format!(".rb-restore-{dead}-2"));
        std::os::unix::fs::symlink("sub", &link).unwrap();
        let live = std::process::id();
        std::fs::write(ws.join(format!(".rb-restore-{live}-0")), "half\n").unwrap();
        std::fs::write(ws.join(".rb-restore-1-nope"), "not a temp\n").unwrap();
        std::fs::write(ws.join("keep.txt"), "kept\n").unwrap();

        sweep_restore_temps(&ws);

        assert!(!ws.join(format!(".rb-restore-{dead}-0")).exists(), "swept");
        assert!(
            !ws.join("sub")
                .join(format!(".rb-restore-{dead}-1"))
                .exists(),
            "swept under a directory"
        );
        assert!(
            link.is_symlink(),
            "a symlink of that name is neither followed nor removed"
        );
        assert!(
            ws.join(format!(".rb-restore-{live}-0")).is_file(),
            "a live process's temp stays"
        );
        assert!(
            ws.join(".rb-restore-1-nope").is_file(),
            "another shape stays"
        );
        assert!(ws.join("keep.txt").is_file(), "everything else stays");
    }

    /// A restore takes the dead temps away, not only the function that
    /// names them: one is gone once a restore of the workspace ends.
    #[tokio::test]
    async fn a_restore_sweeps_the_dead_temps_it_started_above() {
        let dir = TestDir::new();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.txt"), "one\n").unwrap();
        no_gc(dir.path(), &ws);
        let store = store(dir.path(), None);
        store.snapshot("s1", &ws, &options(), Some("m1")).await;

        std::fs::write(ws.join("a.txt"), "changed\n").unwrap();
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let dead = child.id();
        child.wait().unwrap();
        let temp = ws.join(format!(".rb-restore-{dead}-0"));
        std::fs::write(&temp, "half a write\n").unwrap();
        killed_restore(dir.path(), dead, &ws);

        match store.restore("s1", &ws, &options(), "m1").await {
            RestoreOutcome::Restored(report) => assert_eq!(report.restored, ["a.txt"]),
            other => panic!("restore did not happen: {other:?}"),
        }
        assert!(!temp.exists(), "the dead temp is swept");
    }

    /// With no interrupted restore to clean after, a rewind and an apply
    /// walk no workspace at all: the journal directory read is the only
    /// directory read the sweep makes, so the interactive path pays
    /// nothing for leftovers that are not there.
    #[tokio::test]
    async fn a_rewind_and_an_apply_walk_no_workspace_when_no_restore_was_interrupted() {
        let dir = TestDir::new();
        let root = dir.path().join("root");
        let ws = dir.path().join("ws");
        // A few hundred files over a few directories: enough that a walk
        // would show in the count, few enough to stay fast.
        for d in 0..3 {
            let d = ws.join(format!("d{d}"));
            std::fs::create_dir_all(&d).unwrap();
            for f in 0..100 {
                std::fs::write(d.join(format!("f{f:03}.txt")), "base\n").unwrap();
            }
        }
        std::fs::create_dir_all(&root).unwrap();
        no_gc(&root, &ws);
        let snapshots = store(&root, None);
        snapshots.snapshot("s1", &ws, &options(), Some("m1")).await;

        // A rewind that both writes a path back and removes one.
        std::fs::write(ws.join("d0").join("f000.txt"), "changed\n").unwrap();
        std::fs::write(ws.join("d0").join("new.txt"), "added\n").unwrap();
        let before = sweep_read_dirs();
        match snapshots.restore("s1", &ws, &options(), "m1").await {
            RestoreOutcome::Restored(report) => {
                assert_eq!(report.restored, ["d0/f000.txt"], "{report:?}");
                assert_eq!(report.removed, ["d0/new.txt"], "{report:?}");
            }
            other => panic!("restore did not happen: {other:?}"),
        }
        assert_eq!(
            sweep_read_dirs(),
            before,
            "a rewind with nothing to sweep walks no workspace"
        );

        // An apply of a child's edit, the same path an apply of a real
        // session takes.
        let base = snapshots
            .agent_base("parent", "child", &ws, &options())
            .await
            .expect("the base commit")
            .commit;
        require_worktrees(&snapshots).await;
        let wt = dir.path().join("child-ws");
        snapshots.worktree_add(&ws, &wt, &base).await.expect("add");
        std::fs::write(wt.join("d1").join("f000.txt"), "the child's edit\n").unwrap();
        let before = sweep_read_dirs();
        match snapshots
            .worktree_apply(
                "parent",
                &ws,
                &options(),
                &WorktreeChild {
                    shadow: shadow_of(&root, &ws),
                    dir: wt.clone(),
                    base: base.clone(),
                },
                &["d1/f000.txt".to_string()],
                &HashMap::new(),
            )
            .await
        {
            ApplyOutcome::Applied { restored, .. } => assert_eq!(restored, ["d1/f000.txt"]),
            other => panic!("apply did not happen: {other:?}"),
        }
        assert_eq!(
            sweep_read_dirs(),
            before,
            "an apply with nothing to sweep walks no workspace"
        );
    }

    /// What a killed restore leaves is cleaned through the journal it
    /// left: opening a store on the same root, and the next restore of
    /// the workspace, each walk the workspace the dead entry names and
    /// take its temps and the entry away — and leave a live process's
    /// temp and every other name alone.
    #[tokio::test]
    async fn a_killed_restores_leftovers_are_swept_through_the_journal() {
        let dir = TestDir::new();
        let root = dir.path().join("root");
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(ws.join("sub")).unwrap();
        std::fs::write(ws.join("a.txt"), "one\n").unwrap();
        std::fs::create_dir_all(&root).unwrap();
        no_gc(&root, &ws);
        let snapshots = store(&root, None);
        snapshots.snapshot("s1", &ws, &options(), Some("m1")).await;
        let live = std::process::id();

        let mut child = std::process::Command::new("true").spawn().unwrap();
        let dead = child.id();
        child.wait().unwrap();

        let leave = |dead: u32| {
            killed_restore(&root, dead, &ws);
            std::fs::write(ws.join(format!(".rb-restore-{dead}-0")), "half\n").unwrap();
            std::fs::write(
                ws.join("sub").join(format!(".rb-restore-{dead}-1")),
                "half\n",
            )
            .unwrap();
            std::fs::write(ws.join(format!(".rb-restore-{live}-0")), "live\n").unwrap();
            std::fs::write(ws.join(".rb-restore-1-nope"), "not a temp\n").unwrap();
        };
        let assert_swept = |dead: u32| {
            assert!(
                !ws.join(format!(".rb-restore-{dead}-0")).exists(),
                "swept at the workspace root"
            );
            assert!(
                !ws.join("sub")
                    .join(format!(".rb-restore-{dead}-1"))
                    .exists(),
                "swept under a directory"
            );
            assert!(
                !journal_dir(&root).join(format!("{dead}-0.json")).exists(),
                "the entry goes with what it found"
            );
            assert!(
                ws.join(format!(".rb-restore-{live}-0")).is_file(),
                "a live process's temp stays"
            );
            assert!(ws.join("a.txt").is_file(), "everything else stays");
        };

        // Opening a store on the same root sweeps.
        leave(dead);
        store(&root, None);
        assert_swept(dead);
        assert!(
            ws.join(".rb-restore-1-nope").is_file(),
            "another shape stays"
        );

        // So does the next restore of the workspace.
        std::fs::write(ws.join("a.txt"), "changed\n").unwrap();
        leave(dead);
        match snapshots.restore("s1", &ws, &options(), "m1").await {
            RestoreOutcome::Restored(report) => assert_eq!(report.restored, ["a.txt"]),
            other => panic!("restore did not happen: {other:?}"),
        }
        assert_swept(dead);
    }

    /// A restore's journal entry lives only between its first write and
    /// its end: the `before_change` hook, which runs there, finds it, and
    /// a restore that succeeds, one that is refused before it writes and
    /// one that dies mid-write all leave the journal empty.
    #[tokio::test]
    async fn a_restores_journal_entry_lives_only_between_its_first_write_and_its_end() {
        let dir = TestDir::new();
        let root = dir.path().join("root");
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.txt"), "one\n").unwrap();
        std::fs::create_dir_all(&root).unwrap();
        no_gc(&root, &ws);
        let store = store(&root, None);
        store.snapshot("s1", &ws, &options(), Some("m1")).await;
        let held = || {
            std::fs::read_dir(journal_dir(&root))
                .map(|entries| entries.flatten().count())
                .unwrap_or(0)
        };

        // A restore that writes a.txt back and removes b.txt: the hook
        // runs once per change, inside the window the entry covers.
        std::fs::write(ws.join("a.txt"), "changed\n").unwrap();
        std::fs::write(ws.join("b.txt"), "added\n").unwrap();
        let (journal, calls, with_entry) = (
            journal_dir(&root),
            std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        );
        {
            let (calls, with_entry) = (calls.clone(), with_entry.clone());
            *store.before_change.lock().unwrap() = Some(Box::new(move |_| {
                let entries = std::fs::read_dir(&journal)
                    .map(|entries| entries.flatten().count())
                    .unwrap_or(0);
                calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if entries == 1 {
                    with_entry.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
            }));
        }
        match store.restore("s1", &ws, &options(), "m1").await {
            RestoreOutcome::Restored(report) => {
                assert_eq!(report.restored, ["a.txt"], "{report:?}");
                assert_eq!(report.removed, ["b.txt"], "{report:?}");
            }
            other => panic!("restore did not happen: {other:?}"),
        }
        let seen = calls.load(std::sync::atomic::Ordering::SeqCst);
        assert!(seen > 0, "the hook never ran");
        assert_eq!(
            with_entry.load(std::sync::atomic::Ordering::SeqCst),
            seen,
            "the journal held the entry through every change"
        );
        assert_eq!(held(), 0, "a restore that succeeds leaves no entry");

        // A restore refused before any write never registers.
        match store.restore("s1", &ws, &options(), "never-taken").await {
            RestoreOutcome::Unavailable(reason) => {
                assert!(reason.contains("no file snapshot"), "{reason}")
            }
            other => panic!("restore was not refused: {other:?}"),
        }
        assert_eq!(held(), 0, "a refused restore leaves no entry");

        // A restore that dies mid-write — its removals pass panics —
        // takes its entry away on the way out.
        std::fs::write(ws.join("b.txt"), "added again\n").unwrap();
        *store.before_change.lock().unwrap() = Some(Box::new(|_| panic!("the write pass dies")));
        match store.restore("s1", &ws, &options(), "m1").await {
            RestoreOutcome::Unavailable(reason) => {
                assert!(reason.contains("the removals stopped"), "{reason}")
            }
            other => panic!("restore did not fail: {other:?}"),
        }
        assert_eq!(held(), 0, "a failed restore leaves no entry");
    }

    /// An entry of a live process is neither swept nor removed — its
    /// restore is mid-write — and a file in the journal that does not
    /// parse as an entry goes.
    #[test]
    fn a_live_restores_entry_stays_and_a_file_that_is_not_an_entry_goes() {
        let dir = TestDir::new();
        let root = dir.path().join("root");
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.txt"), "one\n").unwrap();
        std::fs::create_dir_all(&root).unwrap();

        // A live process mid-restore of this workspace, and junk beside
        // its entry.
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let live = child.id();
        killed_restore(&root, live, &ws);
        let temp = ws.join(format!(".rb-restore-{live}-0"));
        std::fs::write(&temp, "half\n").unwrap();
        let junk = journal_dir(&root).join("not-an-entry.json");
        std::fs::write(&junk, "{").unwrap();

        store(&root, None);

        assert!(
            journal_dir(&root).join(format!("{live}-0.json")).is_file(),
            "a live process's entry stays"
        );
        assert!(temp.is_file(), "a live process's temp stays");
        assert!(!junk.exists(), "a file that does not parse goes");

        child.kill().unwrap();
        child.wait().unwrap();
    }

    /// A measurement, never part of the suite: on a workspace of 50,000
    /// files, what the sweep walk costs, and what a rewind and an apply
    /// cost with no interrupted restore to clean after (they must walk
    /// nothing). Run with
    /// `cargo test -p rb-tools --lib sweep_measurement -- --ignored --nocapture`.
    #[tokio::test]
    #[ignore = "a measurement that builds 50,000 files, not a test"]
    async fn sweep_measurement_on_a_fifty_thousand_file_workspace() {
        let dir = TestDir::new();
        let root = dir.path().join("root");
        let ws = dir.path().join("ws");
        const DIRS: usize = 500;
        const FILES: usize = 100;
        for d in 0..DIRS {
            let d = ws.join(format!("d{d:03}"));
            std::fs::create_dir_all(&d).unwrap();
            for f in 0..FILES {
                std::fs::write(d.join(format!("f{f:03}.txt")), "base\n").unwrap();
            }
        }
        // Above the default file limit, so the tree can be snapshotted.
        let wide = || SnapshotOptions {
            max_files: 100_000,
            ..options()
        };
        std::fs::create_dir_all(&root).unwrap();
        no_gc(&root, &ws);
        let snapshots = store(&root, None);
        snapshots.snapshot("s1", &ws, &wide(), Some("m1")).await;

        // The walk itself, as it ran before the journal took it off the
        // interactive path.
        let started = std::time::Instant::now();
        sweep_restore_temps(&ws);
        let walk = started.elapsed();

        // A rewind: every file of one directory changed, so the restore
        // writes 100 of them back.
        for f in 0..FILES {
            std::fs::write(ws.join("d000").join(format!("f{f:03}.txt")), "changed\n").unwrap();
        }
        let before = sweep_read_dirs();
        let started = std::time::Instant::now();
        match snapshots.restore("s1", &ws, &wide(), "m1").await {
            RestoreOutcome::Restored(report) => assert_eq!(report.restored.len(), FILES),
            other => panic!("restore did not happen: {other:?}"),
        }
        let rewind = started.elapsed();
        let rewind_walks = sweep_read_dirs() - before;

        // An apply: a child's copy that edits one file of every
        // directory, applied whole.
        let base = snapshots
            .agent_base("parent", "child", &ws, &wide())
            .await
            .expect("the base commit")
            .commit;
        require_worktrees(&snapshots).await;
        let wt = dir.path().join("child-ws");
        snapshots.worktree_add(&ws, &wt, &base).await.expect("add");
        let asked: Vec<String> = (0..DIRS).map(|d| format!("d{d:03}/f000.txt")).collect();
        for path in &asked {
            std::fs::write(wt.join(path), "the child's edit\n").unwrap();
        }
        let before = sweep_read_dirs();
        let started = std::time::Instant::now();
        match snapshots
            .worktree_apply(
                "parent",
                &ws,
                &wide(),
                &WorktreeChild {
                    shadow: shadow_of(&root, &ws),
                    dir: wt.clone(),
                    base: base.clone(),
                },
                &asked,
                &HashMap::new(),
            )
            .await
        {
            ApplyOutcome::Applied { restored, .. } => assert_eq!(restored.len(), DIRS),
            other => panic!("apply did not happen: {other:?}"),
        }
        let apply = started.elapsed();
        let apply_walks = sweep_read_dirs() - before;

        println!(
            "sweep walk of {DIRS}x{FILES} files: {walk:?}; rewind: {rewind:?} \
             ({} directory reads); apply: {apply:?} ({} directory reads)",
            rewind_walks, apply_walks
        );
        assert_eq!(
            rewind_walks, 0,
            "a rewind with nothing to sweep walks nothing"
        );
        assert_eq!(
            apply_walks, 0,
            "an apply with nothing to sweep walks nothing"
        );
    }

    /// The child's change list drops a restore temp even when the exclude
    /// file the copy stages under is one from before the temp names were
    /// excluded — the diff is the last thing that may take such a name for
    /// the child's work.
    #[tokio::test]
    async fn the_childs_change_list_drops_a_restore_temp() {
        let dir = TestDir::new();
        let root = dir.path().join("root");
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.txt"), "one\n").unwrap();
        let snapshots = store(&root, None);
        require_worktrees(&snapshots).await;
        let base = snapshots
            .agent_base("parent", "child", &ws, &options())
            .await
            .expect("the base commit");
        let base = base.commit;
        let shadow = shadow_of(&root, &ws);
        let wt = dir.path().join("child-ws");
        snapshots.worktree_add(&ws, &wt, &base).await.expect("add");
        // An exclude file from before the temp names were on the list.
        std::fs::write(
            shadow.join("info").join("exclude"),
            ".git/\nnode_modules/\n",
        )
        .unwrap();
        std::fs::write(wt.join("notes.txt"), "the child's work\n").unwrap();
        std::fs::write(wt.join(".rb-restore-5-0"), "half a write\n").unwrap();

        let changes = snapshots
            .worktree_changes(&shadow, &wt, &base)
            .await
            .expect("changes");

        assert_eq!(changes.files.len(), 1, "{changes:?}");
        assert_eq!(changes.files[0].path, "notes.txt", "{changes:?}");
        assert!(
            changes.blobs.keys().all(|path| path != ".rb-restore-5-0"),
            "{changes:?}"
        );
    }

    /// Tracked files under an excluded name are judged against the snapshot
    /// limits before they are layered into a base: the judge never sees them
    /// (they are excluded from its listing too), and a repository that
    /// committed its `node_modules/` must not be hashed whole into every
    /// isolated copy. Over a limit nothing is layered; the name lands in the
    /// base's `skipped` with the reason, and the copy the child checks out
    /// goes without it.
    #[tokio::test]
    async fn tracked_files_over_the_snapshot_limits_are_named_as_skipped() {
        let dir = TestDir::new();
        let root = dir.path().join("root");
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(ws.join("node_modules/pkg")).unwrap();
        std::fs::create_dir_all(ws.join("src")).unwrap();
        for name in ["a", "b", "c"] {
            std::fs::write(ws.join(format!("node_modules/{name}.js")), "module\n").unwrap();
        }
        std::fs::write(ws.join("src/lib.rs"), "fn main() {}\n").unwrap();
        // A real repository that tracks the directory under the excluded
        // name, the way a committed `node_modules/` is.
        let run = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(&ws)
                .args(args)
                .output()
                .expect("run git");
            assert!(
                out.status.success(),
                "git {:?} in {}: {}",
                args,
                ws.display(),
                String::from_utf8_lossy(&out.stderr)
            );
        };
        run(&["init", "--quiet"]);
        run(&["add", "-A"]);

        let snapshots = store(&root, None);
        let options = SnapshotOptions {
            max_files: 2,
            ..SnapshotOptions::default()
        };
        let base = snapshots
            .agent_base("parent", "child", &ws, &options)
            .await
            .expect("the base commit");
        assert_eq!(
            base.skipped,
            vec![SkippedPath::new(
                "node_modules",
                SKIPPED_OVER_SNAPSHOT_LIMITS
            )],
            "the over-limit name is named as skipped with the reason"
        );
        assert_eq!(base.commit.len(), 40, "{}", base.commit);
        require_worktrees(&snapshots).await;
        let wt = dir.path().join("child-ws");
        snapshots
            .worktree_add(&ws, &wt, &base.commit)
            .await
            .expect("add");
        assert!(
            !wt.join("node_modules/a.js").exists(),
            "the over-limit tracked files are not layered into the copy"
        );
        assert_eq!(
            std::fs::read_to_string(wt.join("src/lib.rs")).unwrap(),
            "fn main() {}\n",
            "the workspace's other files still reach the copy"
        );
    }

    /// A change of only the file's mode (a `chmod`) carries no line counts
    /// that show it: the diff entry says `mode_changed` instead of looking
    /// like nothing happened.
    #[tokio::test]
    async fn a_mode_only_change_is_reported_as_mode_changed() {
        let dir = TestDir::new();
        let root = dir.path().join("root");
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("run.sh"), "#!/bin/sh\ntrue\n").unwrap();
        let snapshots = store(&root, None);
        require_worktrees(&snapshots).await;
        let base = snapshots
            .agent_base("parent", "child", &ws, &options())
            .await
            .expect("the base commit");
        let base = base.commit;
        let shadow = shadow_of(&root, &ws);
        let wt = dir.path().join("child-ws");
        snapshots.worktree_add(&ws, &wt, &base).await.expect("add");

        std::fs::set_permissions(wt.join("run.sh"), Permissions::from_mode(0o755)).unwrap();
        let changes = snapshots
            .worktree_changes(&shadow, &wt, &base)
            .await
            .expect("changes");
        assert_eq!(
            changes.files,
            vec![FileChange {
                path: "run.sh".to_string(),
                status: "modified",
                added: Some(0),
                removed: Some(0),
                mode_changed: true,
            }],
            "{changes:?}"
        );
        assert!(changes.skipped.is_empty(), "{changes:?}");
        assert_eq!(changes.blobs.len(), 1, "{changes:?}");
    }

    /// Reading the workspace's tracked files runs git against the user's
    /// own repository, so a config of theirs that names a program must not
    /// run: a `core.fsmonitor` hook that writes a marker never does, and
    /// the whole `.git` comes out byte-identical, with the tracked file
    /// still reaching the copy.
    #[tokio::test]
    async fn reading_the_tracked_files_runs_no_program_of_the_users_repo() {
        let dir = TestDir::new();
        let root = dir.path().join("root");
        let ws = dir.path().join("ws");
        let marker = dir.path().join("fsmonitor-ran");
        std::fs::create_dir_all(ws.join("build")).unwrap();
        std::fs::write(ws.join("build/generated.rs"), "fn one() {}\n").unwrap();
        let hook = dir.path().join("fsmonitor.sh");
        std::fs::write(
            &hook,
            format!("#!/bin/sh\necho ran > {:?}\n", marker.to_string_lossy()),
        )
        .unwrap();
        std::fs::set_permissions(&hook, Permissions::from_mode(0o755)).unwrap();
        let run = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(&ws)
                .args(args)
                .output()
                .expect("run git");
            assert!(
                out.status.success(),
                "git {:?} in {}: {}",
                args,
                ws.display(),
                String::from_utf8_lossy(&out.stderr)
            );
        };
        run(&["init", "--quiet"]);
        run(&["add", "build/generated.rs"]);
        run(&["config", "core.fsmonitor", &hook.to_string_lossy()]);
        let user_git = ws.join(".git");
        let before = tree_digest(&user_git);

        let snapshots = store(&root, None);
        let base = snapshots
            .agent_base("parent", "child", &ws, &options())
            .await
            .expect("the base commit");
        assert!(base.skipped.is_empty(), "{:?}", base.skipped);
        let base = base.commit;
        assert!(!marker.exists(), "the fsmonitor hook never ran");
        assert_eq!(
            tree_digest(&user_git),
            before,
            "the user's .git changed while the base was taken"
        );
        require_worktrees(&snapshots).await;
        let wt = dir.path().join("child-ws");
        snapshots.worktree_add(&ws, &wt, &base).await.expect("add");
        assert_eq!(
            std::fs::read_to_string(wt.join("build/generated.rs")).unwrap(),
            "fn one() {}\n",
            "the tracked file still reaches the copy"
        );
    }

    /// A workspace the snapshot store refuses gives no isolated copy: the
    /// spawn is refused with that reason, not fallen back to `shared`.
    #[tokio::test]
    async fn a_refused_workspace_refuses_the_agent_base() {
        let dir = TestDir::new();
        let home = std::fs::canonicalize(dir.path().join("home")).unwrap_or_else(|_| {
            std::fs::create_dir_all(dir.path().join("home")).unwrap();
            std::fs::canonicalize(dir.path().join("home")).unwrap()
        });
        let snapshots = store(&dir.path().join("root"), Some(home.clone()));
        let error = snapshots
            .agent_base("parent", "child", &home, &options())
            .await
            .expect_err("the home directory is out of bounds");
        assert!(matches!(error, WorktreeError::Refused(_)), "{error:?}");
        assert!(error.reason().contains("home directory"), "{error:?}");
    }

    /// A recursive digest of a directory tree, so a test can say a whole
    /// directory is byte-identical to what it was.
    fn tree_digest(path: &Path) -> String {
        fn walk(path: &Path, out: &mut String) {
            let meta = std::fs::symlink_metadata(path).unwrap();
            out.push_str(&format!("{}:{}:", path.display(), meta.len()));
            if meta.is_dir() {
                let mut names: Vec<_> = std::fs::read_dir(path)
                    .unwrap()
                    .map(|entry| entry.unwrap().file_name())
                    .collect();
                names.sort();
                for name in names {
                    walk(&path.join(name), out);
                }
            }
        }
        let mut out = String::new();
        walk(path, &mut out);
        out
    }
}
