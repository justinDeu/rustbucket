//! Isolated checkouts for child agents. A `project_worktree` uses an actual
//! project branch in a separate directory. It never enters the snapshot
//! apply, staging, discard or forced removal paths.
//!
//! A spawn that asks for `worktree` isolation takes a fresh snapshot of the
//! parent's workspace root, pins its tree as one commit under
//! `refs/rb/agents/<child id>` in the workspace's shadow repo, and checks
//! the commit out as a detached worktree at
//! `<data>/agent-worktrees/<child id>`. The child's `cwd` and its own
//! read-and-write root become the copy; the parent's real root stays a
//! read-only root, and every write the file tools attempt there is refused.
//! The shadow repo is the copy's git directory, so `git status` inside it
//! shows the child's changes against the base and no history the parent
//! does not have.
//!
//! What the bookkeeping needs to know outlives the run: a marker file beside
//! the worktrees names the root tree (for the `max_worktrees` cap), the
//! parent's real root and the base commit (for the diff at the run's end),
//! so a resumed child and the cleanup of a deleted session find it without a
//! live child. A finished child's copy stays until its session is deleted —
//! applying or discarding the changes is the parent's decision.

use crate::Engine;
use rb_agent::agents::{ChildPlan, ChildWorktree, SpawnContext};
use rb_schema::session::{RootAccess, SpawnIsolation, WorkspaceRoot};
use rb_tools::project_worktree::ProjectWorktree;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The most files one run's `changes` payload lists; the rest are cut with
/// `truncated: true`.
pub(crate) const CHANGES_CAP: usize = 2000;

/// What the engine notes beside a child's worktree, as
/// `<data>/agent-worktrees/<child id>.json`.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct WorktreeMarker {
    /// The root session of the tree the child belongs to: the
    /// `max_worktrees` cap counts per tree.
    pub root_session_id: String,
    /// The parent's real workspace root the copy was made from, canonical.
    pub workspace: PathBuf,
    /// The copy, which is the child's working directory.
    pub dir: PathBuf,
    /// The shadow repo the copy is a worktree of. It lives under the data
    /// directory, so it outlives the workspace moving or going away, and
    /// the copy can be removed without resolving the workspace again.
    #[serde(default)]
    pub shadow: PathBuf,
    /// Present only for a real project branch. No shadow repository is used.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<ProjectWorktree>,
    /// The commit at which the checkout began.
    pub base_commit: String,
    /// Paths the copy skipped making itself: a directory over the file cap
    /// of the reflink copies. They ride the `changes` payload's `skipped`
    /// list at the run's end, so a resumed child still names them.
    #[serde(default)]
    pub skipped: Vec<rb_tools::snapshots::SkippedPath>,
    /// Paths an apply already wrote into the parent's workspace, with what
    /// the copy held when they went, so a later apply of the same copy asks
    /// for a path again only once the copy moved it: the parent may have
    /// changed the file since, and the copy is kept only for what is left.
    #[serde(default)]
    pub applied: Vec<AppliedPath>,
    /// When the copy was made, unix seconds.
    pub created_at: u64,
}

/// A path an apply wrote into the parent's workspace, with the blob the
/// copy's staged tree held for it — `None` for a deletion the apply
/// removed — and what that write did to the workspace: the merged blob it
/// left there and the blob the path held before. While the copy's blob is
/// still the one recorded and the workspace honours the write — it holds
/// the written blob, or some newer content of the parent's own — asking
/// for the path again changes nothing and is reported as already applied:
/// a child that resumed and re-edited moves the copy's blob, and a rewind
/// that put pre-apply content back at the path un-does the write, and
/// either way the next apply takes the path again.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct AppliedPath {
    pub path: String,
    pub blob: Option<String>,
    /// The merged blob the apply wrote, absent for a deletion (and for a
    /// record from before the field existed, which the next apply answers
    /// by taking the path again).
    #[serde(default)]
    pub written: Option<String>,
    /// The blob the workspace held at the path before the apply wrote it,
    /// absent when the path was not there: the content a rewind of the
    /// apply's turn puts back. A workspace holding it — or the merge
    /// base's blob — holds pre-apply content, not a parent's newer edit.
    /// `Some("")` marks a no-op over a path neither tree had — a deletion
    /// both the parent and the child had already made — which must not
    /// read as a record from before the field existed; no real oid is
    /// empty.
    #[serde(default)]
    pub from: Option<String>,
}

/// A lock per root session, held across the `max_worktrees` count and the
/// marker write of a spawn, so two spawns of one tree cannot both pass the
/// cap before either writes its marker, and across an apply or a discard
/// of a copy, so two of them cannot read a marker the other is saving.
///
/// # Lock order
///
/// The locks an isolated workspace's work takes are taken in this order,
/// never another, and a lock further down is never held while one higher
/// up is waited for:
///
/// 1. The session record's mutex. A turn holds its session's for the whole
///    turn, so a spawn or an apply that is a tool call of the turn comes
///    in holding it. Any other apply takes it first and alone — to read
///    the writable roots — and lets go before step 2
///    ([`crate::Engine::apply_child_changes`]).
/// 2. The child's run gate ([`crate::spawn::SpawnService::try_claim_child_run`]).
///    It is only ever tried, never waited on: an apply polls it for a run
///    winding down with nothing below held, and gives up after a bound.
/// 3. This root lock.
///
///    3.5. The session's mode lock (`Sessions::mode_lock`), taken by
///    a client apply's plan-mode re-check under the root lock and let go
///    at once. Its other takers hold it alone or right after the record
///    (step 1), and none of them waits for a root lock, a gate or the
///    serial lock while it is held.
/// 4. The snapshot store's per-shadow serial lock, inside
///    `rb_tools::snapshots`. A leaf: nothing the store does while it holds
///    it calls back into the engine.
///
/// The takers: `create_child_worktree` (1, when it runs as a turn's tool
/// call, then 3, then 4 through `agent_base` and `worktree_add`) and the
/// apply (1, 2, 3, 3.5 for a client's, 4 through `worktree_changes` and
/// `worktree_apply`). A session's deletion and the listing of a child's
/// changes take 3 and then 4, holding neither 1 nor 2.
/// Short map mutexes (the spawn table, the gates, the active turns) are
/// taken and dropped inside one step and never held across an await.
#[derive(Default)]
pub(crate) struct WorktreeLocks {
    locks: std::sync::Mutex<std::collections::HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Test-only: the next apply that takes a root lock says so on the
    /// first `Notify` and waits on the second before it goes on.
    #[cfg(test)]
    pub(crate) apply_pause: std::sync::Mutex<Option<ApplyPause>>,
}

/// Where an apply holding its root lock stops for a test: `reached` is
/// notified once the lock is held, and the apply waits for `release`.
#[cfg(test)]
pub(crate) struct ApplyPause {
    pub(crate) reached: Arc<tokio::sync::Notify>,
    pub(crate) release: Arc<tokio::sync::Notify>,
}

impl WorktreeLocks {
    /// Test-only: stop at the pause a test set, once.
    #[cfg(test)]
    pub(crate) async fn pause_apply(&self) {
        let pause = self
            .apply_pause
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(pause) = pause {
            pause.reached.notify_one();
            pause.release.notified().await;
        }
    }

    pub(crate) fn lock_of(&self, root: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self.locks.lock().unwrap_or_else(|e| e.into_inner());
        locks
            .entry(root.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }
}

impl WorktreeMarker {
    pub(super) fn checkout(&self) -> ChildWorktree {
        ChildWorktree {
            dir: self.dir.clone(),
            source: self.workspace.clone(),
            shadow: self.shadow.clone(),
            project: self.project.clone(),
            base_commit: self.base_commit.clone(),
            skipped: self.skipped.clone(),
        }
    }

    /// A marker of a copy at `dir`, from `workspace`, in `shadow`, detached
    /// at `base`, made `created_at` unix seconds ago.
    #[cfg(test)]
    pub(crate) fn marker_of(
        root_session_id: &str,
        workspace: &std::path::Path,
        dir: &std::path::Path,
        shadow: &std::path::Path,
        base_commit: &str,
        created_at: u64,
    ) -> Self {
        Self {
            root_session_id: root_session_id.to_string(),
            workspace: workspace.to_path_buf(),
            dir: dir.to_path_buf(),
            shadow: shadow.to_path_buf(),
            project: None,
            base_commit: base_commit.to_string(),
            skipped: Vec::new(),
            applied: Vec::new(),
            created_at,
        }
    }
}

/// A marker younger than this is never swept: its child may still be
/// starting, its session not saved yet.
const SWEEP_MIN_AGE_SECS: u64 = 300;

impl Engine {
    /// The directory of `child_id`'s isolated workspace.
    pub(crate) fn worktree_dir(&self, child_id: &str) -> PathBuf {
        self.paths.data_dir.join("agent-worktrees").join(child_id)
    }

    /// Separate from the shadow copies, whose unmarked directories the
    /// engine can safely delete after a crash.
    pub(crate) fn checkout_dir(&self, plan: &ChildPlan) -> PathBuf {
        if plan.isolation == SpawnIsolation::ProjectWorktree {
            self.paths
                .data_dir
                .join("project-worktrees")
                .join(&plan.child_session_id)
        } else {
            self.worktree_dir(&plan.child_session_id)
        }
    }

    fn worktree_marker_path(&self, child_id: &str) -> PathBuf {
        self.paths
            .data_dir
            .join("agent-worktrees")
            .join(format!("{child_id}.json"))
    }

    /// The marker of `child_id`'s isolated workspace, when it has one. A
    /// marker from before the shadow was noted gets it filled in from the
    /// workspace, best effort: the workspace may already be gone.
    pub(crate) fn read_worktree_marker(&self, child_id: &str) -> Option<WorktreeMarker> {
        let text = std::fs::read_to_string(self.worktree_marker_path(child_id)).ok()?;
        let mut marker: WorktreeMarker = serde_json::from_str(&text).ok()?;
        if marker.project.is_none()
            && marker
                .dir
                .starts_with(self.paths.data_dir.join("project-worktrees"))
        {
            // A damaged project marker must never enter shadow staging
            // or removal just because its project field is missing.
            return None;
        }
        if marker.project.is_none() && marker.shadow.as_os_str().is_empty() {
            marker.shadow = self
                .snapshots
                .shadow_for(&marker.workspace)
                .unwrap_or_default();
        }
        Some(marker)
    }

    /// Write `child_id`'s marker back, the way the spawn wrote it. A write
    /// that fails is a warning, not a failure: the copy, the shadow and the
    /// pinned base it names are all still there, and only what an apply
    /// already took is lost — the next apply may write those paths again.
    pub(crate) fn save_worktree_marker(&self, child_id: &str, marker: &WorktreeMarker) {
        if let Err(e) = std::fs::write(
            self.worktree_marker_path(child_id),
            serde_json::to_vec(marker).unwrap_or_default(),
        ) {
            tracing::warn!(child = %child_id, "note the isolated workspace's marker: {e}");
        }
    }

    /// Every marker under the worktree root, with its child id. The id is
    /// the marker file's stem, so it is judged the way a session id is
    /// judged before anything is built from it.
    fn all_worktree_markers(&self) -> Vec<(String, WorktreeMarker)> {
        let dir = self.paths.data_dir.join("agent-worktrees");
        let Ok(entries) = std::fs::read_dir(&dir) else {
            return Vec::new();
        };
        let mut found = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(child_id) = path.file_stem().and_then(|stem| stem.to_str()) else {
                continue;
            };
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            if !rb_agent::session::store::is_valid_id(child_id) {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            let Ok(marker) = serde_json::from_str::<WorktreeMarker>(&text) else {
                continue;
            };
            let mut marker = marker;
            if marker.project.is_none() && marker.shadow.as_os_str().is_empty() {
                marker.shadow = self
                    .snapshots
                    .shadow_for(&marker.workspace)
                    .unwrap_or_default();
            }
            found.push((child_id.to_string(), marker));
        }
        found
    }

    /// The isolated workspaces of one root tree whose copy is still there.
    /// Only counts: the sweep owns removal, so a marker whose copy is gone
    /// counts nothing here and loses its ref there.
    pub(crate) fn worktrees_of_root(&self, root_session_id: &str) -> Vec<WorktreeMarker> {
        self.all_worktree_markers()
            .into_iter()
            .filter(|(_, marker)| marker.dir.is_dir() && marker.root_session_id == root_session_id)
            .map(|(_, marker)| marker)
            .collect()
    }

    /// Take away the workspaces nothing owns: a copy whose session is gone
    /// (a start that failed before its first save, a daemon crash, a
    /// session removed behind the daemon's back) and the leftovers of a
    /// copy that is already gone. Live children and copies young enough to
    /// still be starting are left alone, and so is a copy the spawn table
    /// still knows, which is the only record of a child that runs without
    /// a session of its own. A store the sweep cannot read stops the whole
    /// sweep: "could not look" is not "no session", and a marker that
    /// looks expired only by its wall-clock age may belong to a live run
    /// after all (a suspended machine's clock jumped). Nothing errors:
    /// what cannot be removed is logged and retried by the next sweep.
    pub(crate) async fn sweep_worktree_markers(&self) {
        for (child_id, marker) in self.all_worktree_markers() {
            if self.get_runtime(&child_id).await.is_some() {
                continue;
            }
            if !marker.dir.is_dir() {
                // The copy is gone: its ref and marker must not linger.
                self.unpin_worktree_ref(&child_id, &marker).await;
                let _ = std::fs::remove_file(self.worktree_marker_path(&child_id));
                continue;
            }
            if self.spawns.is_child_session(&child_id) {
                continue;
            }
            match self.store.session_dir_checked(&child_id) {
                Ok(Some(_)) => continue,
                Ok(None) => {}
                Err(e) => {
                    tracing::warn!(
                        child = %child_id,
                        "the session store could not be read, so nothing is swept: {e}"
                    );
                    return;
                }
            }
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|at| at.as_secs())
                .unwrap_or_default();
            if marker.created_at.saturating_add(SWEEP_MIN_AGE_SECS) > now {
                continue;
            }
            tracing::debug!(child = %child_id, "sweep its orphaned workspace copy");
            self.remove_child_worktree(&child_id).await;
        }
    }

    /// Drop the ref pinning `child_id`'s base commit, best effort: the
    /// shadow may be unresolvable (a marker from before it was noted, of a
    /// workspace already gone), and a ref that cannot be dropped is logged,
    /// not fatal.
    async fn unpin_worktree_ref(&self, child_id: &str, marker: &WorktreeMarker) {
        if marker.project.is_some() {
            return;
        }
        let shadow = if marker.shadow.as_os_str().is_empty() {
            match self.snapshots.shadow_for(&marker.workspace) {
                Ok(shadow) => shadow,
                Err(reason) => {
                    tracing::warn!(child = %child_id, "drop its base ref: {reason}");
                    return;
                }
            }
        } else {
            marker.shadow.clone()
        };
        self.unpin_quietly(&shadow, child_id).await;
    }

    /// Unpin and say nothing of a failure beyond a warning: the caller is
    /// already reporting why the copy was not made.
    async fn unpin_quietly(&self, shadow: &std::path::Path, child_id: &str) {
        if let Err(reason) = self.snapshots.unpin_agent_base_in(shadow, child_id).await {
            tracing::warn!(child = %child_id, "unpin its base: {reason}");
        }
    }

    /// Make the isolated workspace of `plan`'s child: a snapshot of the
    /// parent's workspace root pinned as a base commit, a detached worktree
    /// of it, and reflink copies of the ignored build directories the
    /// config names. On any refusal the spawn is refused with the reason
    /// and nothing is left behind — every failure after the pin unpins it
    /// again — and on success the plan's `cwd`, `workspace_roots` and
    /// `worktree` name the copy.
    pub(crate) async fn create_child_worktree(
        &self,
        parent: &SpawnContext,
        plan: &mut ChildPlan,
        options: &rb_schema::config::SpawnOptions,
    ) -> anyhow::Result<()> {
        let workspace = plan.cwd.canonicalize().unwrap_or_else(|_| plan.cwd.clone());
        // A data directory inside the workspace would put the copy and its
        // shadow repo inside the very tree they copy, and every snapshot of
        // the workspace would walk into them. That arrangement is refused,
        // not worked around.
        if self.paths.data_dir.starts_with(&workspace) {
            anyhow::bail!(
                "the isolated workspace cannot be made: the daemon's data directory {} is \
                 inside the workspace {}, so the copy would live inside the tree it copies. \
                 Move the data directory out of the workspace (RUSTBUCKET_DATA_DIR names it).",
                self.paths.data_dir.display(),
                workspace.display()
            );
        }
        if plan.isolation == SpawnIsolation::Worktree && !self.snapshots.worktrees_supported().await
        {
            anyhow::bail!(
                "the isolated workspace needs git 2.43 or newer (the apply's merge-tree call \
                 takes -X, which git merge-tree learned in 2.43), and this machine's git is \
                 older. Spawn the agent without `isolation = \"worktree\"`, or raise git."
            );
        }
        // The lock spans the sweep, the count and the marker write, so two
        // spawns of one root tree cannot both pass the cap before either
        // has a marker, and the sweep cannot take a copy a sibling spawn is
        // between making and noting.
        let root_lock = self.worktree_locks.lock_of(&parent.root_session_id);
        let _root = root_lock.lock().await;
        // Copies nothing owns go first, so the cap counts what is really
        // held and a leak cannot eat it.
        self.sweep_worktree_markers().await;
        // The cap counts every copy of the root tree, finished ones too:
        // an unapplied child's changes are kept somewhere.
        let held = self.worktrees_of_root(&parent.root_session_id).len();
        if held >= options.max_worktrees {
            anyhow::bail!(
                "this tree already holds {held} isolated workspaces, the \
                 rb.opt.spawn.max_worktrees cap of {}. Finish their work (apply or discard \
                 their changes) or delete their sessions before spawning another.",
                options.max_worktrees
            );
        }
        let child_id = plan.child_session_id.clone();
        if plan.isolation == SpawnIsolation::ProjectWorktree {
            self.check_project_workspace(parent, plan, &workspace, options)
                .await?;
            let dir = self.checkout_dir(plan);
            let root = self.paths.data_dir.join("project-worktrees");
            std::fs::create_dir_all(&root)?;
            std::fs::create_dir_all(self.paths.data_dir.join("agent-worktrees"))?;
            anyhow::ensure!(
                root.canonicalize()? == root && !root.starts_with(&workspace),
                "the project worktree directory must be outside the project and not a symlink"
            );
            let (project, base_commit) =
                ProjectWorktree::create(&self.exec, &workspace, &dir, &child_id).await?;
            let checkout = ChildWorktree {
                dir,
                source: workspace,
                shadow: PathBuf::new(),
                project: Some(project),
                base_commit,
                skipped: Vec::new(),
            };
            self.record_checkout(parent, plan, checkout).await?;
            return Ok(());
        }
        // A workspace the snapshot store refuses gives no isolated copy:
        // the spawn is refused with that reason, never silently run shared.
        let config = self.snapshot_config(&parent.session_id).await;
        let mut snapshot_options = rb_tools::snapshots::SnapshotOptions {
            exclude: config.exclude.clone(),
            max_files: config.max_files,
            max_bytes: config.max_bytes,
        };
        // A nested isolated child works in a worktree whose `.git` is a
        // file: it must not be copied into the grandchild's tree.
        snapshot_options.exclude.push(".git".to_string());
        let shadow = self
            .snapshots
            .shadow_for(&workspace)
            .map_err(|e| anyhow::anyhow!("no isolated workspace: {e}"))?;
        let base = self
            .snapshots
            .agent_base(&parent.session_id, &child_id, &workspace, &snapshot_options)
            .await
            .map_err(|e| anyhow::anyhow!("no isolated workspace: {}", e.reason()))?;
        // Everything from here on holds the pinned base, so every failure
        // past it unpins again: a spawn that leaves no session behind may
        // not leave a ref or a copy behind either.
        let dir = self.worktree_dir(&child_id);
        let unpin = |reason: String| -> anyhow::Error {
            tracing::warn!(child = %child_id, "unpin its base after {reason}");
            anyhow::anyhow!("no isolated workspace: {reason}")
        };
        let parent_dir = dir
            .parent()
            .ok_or_else(|| anyhow::anyhow!("no directory to put the workspace in"))?;
        if let Err(e) = std::fs::create_dir_all(parent_dir) {
            self.unpin_quietly(&shadow, &child_id).await;
            return Err(unpin(format!("making the worktree root failed: {e}")));
        }
        if let Err(reason) = self
            .snapshots
            .worktree_add(&workspace, &dir, &base.commit)
            .await
        {
            self.unpin_quietly(&shadow, &child_id).await;
            return Err(unpin(reason));
        }
        // The ignored build directories come back as reflink copies where
        // the filesystem makes them cheap; without reflink support the
        // child builds from scratch, and a copy that fails is a warning,
        // not a refusal. A directory over the snapshot store's file cap is
        // skipped whole and named in the payload's `skipped`, so the parent
        // knows why the child built from scratch. The names the base itself
        // left out (tracked files the snapshot limits kept back) are already
        // named, and the reflink copy below would only copy the live
        // workspace's untracked remainder over their absence, so they stay
        // named as the base left them.
        let mut skipped: Vec<rb_tools::snapshots::SkippedPath> = base.skipped;
        for name in &options.isolation.copy {
            let trimmed = name.trim_end_matches('/');
            let from = workspace.join(trimmed);
            if !from.is_dir() || dir.join(trimmed).exists() {
                // A name the checkout already brought is tracked in the
                // base tree: its files are in the copy, and cloning over
                // them would replace them with the live workspace's.
                continue;
            }
            if skipped.iter().any(|entry| entry.path == trimmed) {
                // A directory whose tracked files the limits kept out of the
                // base: the reason it is named for says more than the file
                // cap would.
                continue;
            }
            // A filesystem without reflinks copies nothing and a copy that
            // fails halfway is removed by the helper itself: either way the
            // child builds from scratch, which is no reason to refuse it.
            match rb_tools::reflink::clone_tree(&from, &dir.join(trimmed), config.max_files).await {
                Ok(rb_tools::reflink::Cloned::Done) => {}
                Ok(rb_tools::reflink::Cloned::Unsupported) => {}
                Ok(rb_tools::reflink::Cloned::TooManyFiles(cap)) => {
                    tracing::warn!(
                        child = %child_id,
                        directory = %trimmed,
                        "the isolated workspace skipped it: over the {cap}-file cap"
                    );
                    skipped.push(rb_tools::snapshots::SkippedPath::new(
                        trimmed,
                        rb_tools::snapshots::SKIPPED_OVER_FILE_CAP,
                    ));
                }
                Err(e) => {
                    tracing::warn!(
                        child = %child_id,
                        directory = %trimmed,
                        "the isolated workspace could not copy it: {e}"
                    );
                }
            }
        }
        let worktree = ChildWorktree {
            dir: dir.clone(),
            source: workspace,
            shadow,
            project: None,
            base_commit: base.commit,
            skipped,
        };
        self.record_checkout(parent, plan, worktree).await
    }

    /// A project branch writes repository metadata. A default spawn grant
    /// by itself never grants that authority. Check this on resume, too.
    pub(super) async fn check_project_workspace(
        &self,
        parent: &SpawnContext,
        plan: &ChildPlan,
        workspace: &Path,
        options: &rb_schema::config::SpawnOptions,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            options.isolation.project_worktrees,
            "project_worktree needs rb.opt.spawn.isolation.project_worktrees = true"
        );
        for mode in [&parent.mode, &plan.mode] {
            anyhow::ensure!(
                mode != "plan"
                    && matches!(
                        parent.modes.get(mode),
                        Some(
                            rb_agent::agents::ModeLeniency::Allow
                                | rb_agent::agents::ModeLeniency::Ask
                        )
                    ),
                "mode {mode} cannot create or resume a project worktree"
            );
        }
        anyhow::ensure!(
            plan.write_refusals.is_empty(),
            "an isolated child cannot create another project worktree"
        );
        let cwd = match self
            .get_runtime(&parent.session_id)
            .await
            .and_then(|rt| rt.working_dir.clone())
        {
            Some(dir) => dir,
            None => self
                .store
                .peek(&parent.session_id)
                .await?
                .working_dir
                .ok_or_else(|| anyhow::anyhow!("the parent has no project directory"))?,
        };
        anyhow::ensure!(
            Path::new(&cwd).canonicalize()? == workspace,
            "project_worktree must start at the parent's working directory"
        );
        Ok(())
    }

    async fn record_checkout(
        &self,
        parent: &SpawnContext,
        plan: &mut ChildPlan,
        worktree: ChildWorktree,
    ) -> anyhow::Result<()> {
        let child_id = &plan.child_session_id;
        let roots = isolated_roots_of(plan, &worktree);
        let marker = WorktreeMarker {
            root_session_id: parent.root_session_id.clone(),
            workspace: worktree.source.clone(),
            dir: worktree.dir.clone(),
            shadow: worktree.shadow.clone(),
            project: worktree.project.clone(),
            base_commit: worktree.base_commit.clone(),
            skipped: worktree.skipped.clone(),
            applied: Vec::new(),
            created_at: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|at| at.as_secs())
                .unwrap_or_default(),
        };
        let marker_path = self.worktree_marker_path(child_id);
        if let Err(e) = serde_json::to_vec(&marker)
            .map_err(std::io::Error::other)
            .and_then(|bytes| std::fs::write(&marker_path, bytes))
        {
            if let Some(project) = &marker.project {
                if let Err(reason) = project
                    .remove_clean(&self.exec, &marker.workspace, &marker.dir)
                    .await
                {
                    tracing::warn!(child = %child_id, "keeping project worktree: {reason}");
                }
            } else {
                self.snapshots
                    .worktree_remove_in(&marker.shadow, &marker.dir)
                    .await
                    .ok();
                self.unpin_quietly(&marker.shadow, child_id).await;
            }
            anyhow::bail!("noting the isolated workspace failed: {e}");
        }
        plan.cwd = worktree.dir.clone();
        plan.workspace_roots = roots;
        plan.worktree = Some(worktree);
        Ok(())
    }

    /// Real checkouts have their own user-managed index. Only a snapshot
    /// may stage files to list a child's work.
    pub(super) async fn checkout_diff(
        &self,
        worktree: &ChildWorktree,
    ) -> anyhow::Result<rb_tools::snapshots::WorktreeDiff> {
        match &worktree.project {
            Some(project) => {
                project
                    .changes(&self.exec, &worktree.dir, &worktree.base_commit)
                    .await
            }
            None => self
                .snapshots
                .worktree_changes(&worktree.shadow, &worktree.dir, &worktree.base_commit)
                .await
                .map_err(anyhow::Error::msg),
        }
    }

    /// The `changes` of an isolated child's run: its workspace, the files
    /// changed there and the paths skipped (a nested repository the copy
    /// never held, a build directory over the copy's file cap), never
    /// applied to the parent's tree. `applied` is always false: applying is
    /// the parent's decision. The copy-time skips come from the worktree,
    /// the diff-time ones from the diff.
    pub(crate) fn worktree_changes_value(
        &self,
        worktree: &ChildWorktree,
        diff: rb_tools::snapshots::WorktreeDiff,
    ) -> serde_json::Value {
        let mut skipped = worktree.skipped.clone();
        for entry in diff.skipped {
            if !skipped.contains(&entry) {
                skipped.push(entry);
            }
        }
        let truncated = diff.files.len() > CHANGES_CAP || skipped.len() > CHANGES_CAP;
        let mut changes = serde_json::json!({
            "workspace": worktree.dir.display().to_string(),
            "files": diff.files.into_iter().take(CHANGES_CAP).collect::<Vec<_>>(),
            "skipped": skipped.into_iter().take(CHANGES_CAP).collect::<Vec<_>>(),
            "truncated": truncated,
            "applied": false,
        });
        if let Some(project) = &worktree.project {
            changes["branch"] = serde_json::json!(project.branch);
            changes["base_commit"] = serde_json::json!(worktree.base_commit);
        }
        changes
    }

    /// Remove `child_id`'s isolated workspace, the ref pinning its base and
    /// its marker. Nothing errors: the session that owned the copy is going
    /// away whatever the worktree thinks of it, and what cannot be removed
    /// is logged. The marker names the shadow repo, so this works after the
    /// parent's workspace itself moved or went away; when git cannot remove
    /// the copy, a directory the engine named goes directly, and a
    /// directory it did not name — like one that would not go — is left
    /// with its marker, for a later attempt or a human.
    pub(crate) async fn remove_child_worktree(&self, child_id: &str) {
        let marker = match self.read_worktree_marker(child_id) {
            Some(marker) => marker,
            None => {
                // No marker (a crash between the worktree and the note of
                // it): the directory, if any, is still ours to take.
                let dir = self.worktree_dir(child_id);
                if dir.is_dir()
                    && let Err(e) = std::fs::remove_dir_all(&dir)
                {
                    tracing::warn!(child = %child_id, "remove its worktree: {e}");
                }
                return;
            }
        };
        if let Some(project) = &marker.project {
            let expected = self.paths.data_dir.join("project-worktrees").join(child_id);
            if marker.dir == expected
                && marker.dir.is_dir()
                && let Err(reason) = project
                    .remove_clean(&self.exec, &marker.workspace, &marker.dir)
                    .await
            {
                tracing::warn!(child = %child_id, dir = %marker.dir.display(), "keeping project worktree: {reason}");
            }
            // A retained checkout now belongs to the user. No later sweep
            // may take it away just because the user committed its changes.
            let _ = std::fs::remove_file(self.worktree_marker_path(child_id));
            return;
        }
        let shadow = marker.shadow.clone();
        let mut removed = true;
        if let Err(reason) = self
            .snapshots
            .worktree_remove_in(&shadow, &marker.dir)
            .await
        {
            tracing::warn!(child = %child_id, "remove its worktree: {reason}");
            // The copy is a directory the engine named, so it goes without
            // git's help. Any other directory is not ours to delete.
            if marker.dir == self.worktree_dir(child_id) {
                if let Err(e) = std::fs::remove_dir_all(&marker.dir) {
                    tracing::warn!(child = %child_id, "remove its worktree directly: {e}");
                    removed = false;
                }
            } else {
                tracing::warn!(
                    child = %child_id,
                    dir = %marker.dir.display(),
                    "the marker names a directory this engine did not make"
                );
                removed = false;
            }
        }
        self.unpin_quietly(&shadow, child_id).await;
        if removed {
            let _ = std::fs::remove_file(self.worktree_marker_path(child_id));
        }
    }
}

/// The note an isolated child's task opens with, naming both paths so the
/// model works in the copy and not in the parent's real tree.
pub(crate) fn isolation_note(worktree: &ChildWorktree) -> String {
    if let Some(project) = &worktree.project {
        return format!(
            "Your workspace is {} on project branch {} from commit {}. Only committed files \
             were checked out. Work in this checkout. The original {} is read-only for you. \
             Git history, refs and remotes are shared. Keep this branch checked out and \
             commit or push only as directed. Nothing is automatically merged.\n\n",
            worktree.dir.display(),
            project.branch,
            worktree.base_commit,
            worktree.source.display()
        );
    }
    format!(
        "Your workspace is {}. It is a copy of {}; the original is read-only for you, \
         so never write under {}. Work under {}. Nested repositories of the workspace \
         are not copied: their directories are empty in your copy, and changes you make \
         inside one are not collected. Your changes are collected from {} \
         when this run ends; they are not applied to {} on their own.\n\n",
        worktree.dir.display(),
        worktree.source.display(),
        worktree.source.display(),
        worktree.dir.display(),
        worktree.dir.display(),
        worktree.source.display(),
    )
}

/// The child's workspace roots for an isolated run: its own copy, the
/// parent's other roots as they were, and the parent's real root as a
/// read-only one.
pub(crate) fn isolated_roots_of(plan: &ChildPlan, worktree: &ChildWorktree) -> Vec<WorkspaceRoot> {
    let mut roots = vec![WorkspaceRoot {
        path: worktree.dir.to_string_lossy().into_owned(),
        access: RootAccess::ReadWrite,
    }];
    for root in &plan.workspace_roots {
        if !roots.iter().any(|kept| kept.path == root.path) {
            roots.push(root.clone());
        }
    }
    rb_tools::scope::merge_root(
        &mut roots,
        &worktree.dir,
        &worktree.source,
        RootAccess::Read,
    );
    roots
}

/// Whether a plan runs isolated, for the places that only ask.
pub(crate) fn isolated(plan: &ChildPlan) -> bool {
    plan.isolation != SpawnIsolation::Shared
}
