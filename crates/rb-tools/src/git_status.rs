//! A directory's git state, read without a shell: the typed
//! [`GitStatus`](rb_schema::status::GitStatus) a status line shows.
//!
//! [`read`] runs two bounded git commands through the caller's [`Exec`]:
//! `git rev-parse` to find the work tree and the git directory, and
//! `git status --porcelain=v2 --branch` for the head, the upstream and the
//! changes. Whether a rebase, merge or the like is under way comes from
//! the files git keeps in its directory, so it costs no process. The status
//! run goes through a [`RepoGuard`] whatever the caller's mode is: a
//! repository's own config can name a program that `git status` starts
//! (`core.fsmonitor`, a clean filter, the `post-index-change` hook), and this
//! read runs on its own, with no one to approve it. It also takes no optional
//! lock, so it never keeps a commit of the user's from taking the index.
//!
//! A read that cannot finish says so ([`Reading::Unknown`]) and never raises:
//! git missing, slower than [`GIT_TIMEOUT`], too chatty to read whole, or a
//! `git status` that fails in a repository `rev-parse` found.

use crate::exec::{Exec, ExecOutcome, ExecPurpose, ProcessSpec};
use crate::git_guard::{RepoGuard, redirecting_env_of_process};
use rb_schema::status::{GitChanges, GitHead, GitOperation, GitStatus, GitUpstream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// How long each of the two git runs may take.
pub const GIT_TIMEOUT: Duration = Duration::from_secs(5);

/// The most `git status` output a read keeps. Past it the counts would be
/// partial, so the read is unknown instead.
const MAX_STATUS_BYTES: usize = 16 * 1024 * 1024;

/// A detached head shows this many characters of the commit.
const SHORT_COMMIT: usize = 7;

/// What a read found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reading {
    /// The directory is in a work tree.
    Repo(GitStatus),
    /// It is in no repository, or in a bare one or the git directory, which
    /// have no work tree to report on.
    NotRepo,
    /// Git did not answer: it is not installed, it ran out of time, or its
    /// output was too large to count.
    Unknown,
}

/// What `git status --porcelain=v2 --branch` says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Porcelain {
    pub head: GitHead,
    pub upstream: Option<GitUpstream>,
    pub changes: GitChanges,
}

/// Read the output of `git status --porcelain=v2 --branch`. `None` when it has
/// no `branch.head` line, which a git too old for `--branch` leaves out. A
/// line this does not know is skipped, so a later git that adds a header
/// breaks nothing.
pub fn parse_porcelain_v2(output: &str) -> Option<Porcelain> {
    let mut head: Option<&str> = None;
    let mut oid: Option<&str> = None;
    let mut upstream: Option<&str> = None;
    let mut counts: Option<(u32, u32)> = None;
    let mut changes = GitChanges::default();
    for line in output.lines() {
        if let Some(header) = line.strip_prefix("# ") {
            if let Some(value) = header.strip_prefix("branch.oid ") {
                oid = Some(value);
            } else if let Some(value) = header.strip_prefix("branch.head ") {
                head = Some(value);
            } else if let Some(value) = header.strip_prefix("branch.upstream ") {
                upstream = Some(value);
            } else if let Some(value) = header.strip_prefix("branch.ab ") {
                counts = parse_ahead_behind(value);
            }
            continue;
        }
        let bytes = line.as_bytes();
        match bytes {
            // An ordinary change or a rename or copy: `1 XY ...`, `2 XY ...`.
            // A dot says that side is unchanged.
            [b'1' | b'2', b' ', index, tree, ..] => {
                if *index != b'.' {
                    changes.staged = changes.staged.saturating_add(1);
                }
                if *tree != b'.' {
                    changes.unstaged = changes.unstaged.saturating_add(1);
                }
                changes.paths = changes.paths.saturating_add(1);
            }
            [b'u', b' ', ..] => {
                changes.conflicts = changes.conflicts.saturating_add(1);
                changes.paths = changes.paths.saturating_add(1);
            }
            [b'?', b' ', ..] => {
                changes.untracked = changes.untracked.saturating_add(1);
                changes.paths = changes.paths.saturating_add(1);
            }
            _ => {}
        }
    }
    let name = head?;
    let head = if name == "(detached)" {
        GitHead::Detached {
            commit: oid.unwrap_or_default().chars().take(SHORT_COMMIT).collect(),
        }
    } else if oid == Some("(initial)") {
        GitHead::Unborn {
            name: name.to_string(),
        }
    } else {
        GitHead::Branch {
            name: name.to_string(),
        }
    };
    // An upstream with no counts is one whose branch was deleted.
    let upstream = upstream.map(|name| match counts {
        Some((ahead, behind)) => GitUpstream {
            name: name.to_string(),
            ahead,
            behind,
            gone: false,
        },
        None => GitUpstream {
            name: name.to_string(),
            ahead: 0,
            behind: 0,
            gone: true,
        },
    });
    Some(Porcelain {
        head,
        upstream,
        changes,
    })
}

/// `+3 -1` as `(3, 1)`.
fn parse_ahead_behind(value: &str) -> Option<(u32, u32)> {
    let (ahead, behind) = value.split_once(' ')?;
    Some((
        ahead.strip_prefix('+')?.parse().ok()?,
        behind.strip_prefix('-')?.parse().ok()?,
    ))
}

/// Where a repository keeps its parts, as `git rev-parse` names them.
struct Layout {
    root: PathBuf,
    git_dir: PathBuf,
    common_dir: PathBuf,
}

enum Located {
    Layout(Layout),
    NotRepo,
    Unknown,
}

/// Where the work tree of `dir` is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Root {
    Repo(PathBuf),
    NotRepo,
    Unknown,
}

/// The root of the work tree `dir` is in: one `git rev-parse`, for a caller
/// that reads a repository from its root and must notice that the directory
/// it was asked about has another.
pub async fn root_of(exec: &Exec, dir: &Path) -> Root {
    match locate(exec, dir).await {
        Located::Layout(layout) => Root::Repo(layout.root),
        Located::NotRepo => Root::NotRepo,
        Located::Unknown => Root::Unknown,
    }
}

/// A conversation's starting checkout. Read the full oid and branch in
/// one bounded probe, without walking the index or the work tree. Older
/// sessions and directories with no commit have no starting revision.
pub async fn starting_checkout(
    exec: &Exec,
    cwd: &Path,
) -> Option<rb_schema::session::SessionCheckout> {
    if !cwd.ancestors().any(|dir| dir.join(".git").exists()) {
        return None;
    }
    let mut spec = git_spec(
        cwd,
        [
            "rev-parse",
            "--show-toplevel",
            "HEAD",
            "--abbrev-ref",
            "HEAD",
        ],
    );
    spec.max_output_bytes = 16 * 1024;
    let ExecOutcome::Completed(out) = exec.capture(spec, None).await.ok()? else {
        return None;
    };
    if !out.exit.success() || out.stdout.truncated {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout.bytes);
    let mut lines = text.lines();
    let (root, revision, head) = (lines.next()?, lines.next()?, lines.next()?);
    if lines.next().is_some() {
        return None;
    }
    Some(rb_schema::session::SessionCheckout {
        root: root.to_owned(),
        branch: (head != "HEAD").then(|| head.to_owned()),
        revision: revision.to_owned(),
    })
}

/// The state of the repository `cwd` is in. `exec` starts the git runs, so a
/// sandbox wrapper the host set applies; the repository-program guard is added
/// here for the one run that needs it.
pub async fn read(exec: &Exec, cwd: &Path) -> Reading {
    let layout = match locate(exec, cwd).await {
        Located::Layout(layout) => layout,
        Located::NotRepo => return Reading::NotRepo,
        Located::Unknown => return Reading::Unknown,
    };
    // What the repository's config would have `git status` run, read first and
    // without holding a thread. When git cannot say, nothing starts in it.
    let Some(guard) = RepoGuard::read(cwd, GIT_TIMEOUT).await else {
        return Reading::Unknown;
    };
    let guarded = exec.clone().with_wrapper(Arc::new(guard));
    let mut spec = git_spec(
        cwd,
        [
            "--no-optional-locks",
            "status",
            "--porcelain=v2",
            "--branch",
        ],
    );
    spec.max_output_bytes = MAX_STATUS_BYTES;
    let output = match guarded.capture(spec, None).await {
        Ok(ExecOutcome::Completed(capture)) if capture.exit.success() => {
            if capture.stdout.truncated {
                return Reading::Unknown;
            }
            String::from_utf8_lossy(&capture.stdout.bytes).into_owned()
        }
        // `git status` failed in a repository `rev-parse` found a moment ago:
        // a clean filter that is required and was switched off, a corrupt
        // index. That says nothing of whether there is a repository, so the
        // last state stands, unless the repository is gone.
        Ok(ExecOutcome::Completed(_)) => {
            return match locate(exec, cwd).await {
                Located::NotRepo => Reading::NotRepo,
                _ => Reading::Unknown,
            };
        }
        _ => return Reading::Unknown,
    };
    let Some(porcelain) = parse_porcelain_v2(&output) else {
        return Reading::Unknown;
    };
    let linked_worktree = is_linked(cwd, &layout).await;
    Reading::Repo(GitStatus {
        root: layout.root.display().to_string(),
        head: porcelain.head,
        upstream: porcelain.upstream,
        changes: porcelain.changes,
        operation: operation_in(&absolute(cwd, &layout.git_dir)).await,
        linked_worktree,
        stale: false,
    })
}

fn git_spec<'a>(cwd: &Path, args: impl IntoIterator<Item = &'a str>) -> ProcessSpec {
    let mut spec = ProcessSpec::new("git", cwd, ExecPurpose::Helper)
        .args(args)
        .timeout(GIT_TIMEOUT);
    // A prompt would hold the run to its timeout.
    spec.env.set("GIT_TERMINAL_PROMPT", "0");
    // The daemon's own environment must not point this read at another
    // repository or hand it config. This is a probe of the daemon, not a call
    // of a session: nothing the session's scripts set for its processes
    // applies to it.
    spec.env.remove = redirecting_env_of_process();
    spec
}

/// `git rev-parse --show-toplevel --git-dir --git-common-dir`: no process
/// reads a repository's config for a program here, so it needs no guard.
async fn locate(exec: &Exec, cwd: &Path) -> Located {
    let spec = git_spec(
        cwd,
        [
            "rev-parse",
            "--show-toplevel",
            "--git-dir",
            "--git-common-dir",
        ],
    );
    let capture = match exec.capture(spec, None).await {
        Ok(ExecOutcome::Completed(capture)) => capture,
        _ => return Located::Unknown,
    };
    if !capture.exit.success() {
        return Located::NotRepo;
    }
    let text = String::from_utf8_lossy(&capture.stdout.bytes);
    let mut lines = text.lines();
    let (Some(root), Some(git_dir), Some(common_dir)) = (lines.next(), lines.next(), lines.next())
    else {
        return Located::Unknown;
    };
    Located::Layout(Layout {
        root: PathBuf::from(root),
        git_dir: PathBuf::from(git_dir),
        common_dir: PathBuf::from(common_dir),
    })
}

/// `path` as git printed it: relative to `cwd` unless it is absolute.
fn absolute(cwd: &Path, path: &Path) -> PathBuf {
    cwd.join(path)
}

/// Whether `cwd` is in a linked worktree: its git directory is not the
/// repository's common one. Git prints each relative to `cwd` or absolute,
/// depending on where in the tree `cwd` is, so both are resolved first.
async fn is_linked(cwd: &Path, layout: &Layout) -> bool {
    let git_dir = tokio::fs::canonicalize(absolute(cwd, &layout.git_dir)).await;
    let common = tokio::fs::canonicalize(absolute(cwd, &layout.common_dir)).await;
    matches!((git_dir, common), (Ok(a), Ok(b)) if a != b)
}

/// The operation `git_dir` shows under way. Git keeps a marker for each:
/// a directory for a rebase, a file for the others. A rebase outranks the
/// pick it is applying, and any of them the bisect that may run beside them.
async fn operation_in(git_dir: &Path) -> Option<GitOperation> {
    async fn has(git_dir: &Path, name: &str) -> bool {
        tokio::fs::try_exists(git_dir.join(name))
            .await
            .unwrap_or(false)
    }
    if has(git_dir, "rebase-merge").await {
        return Some(GitOperation::Rebase);
    }
    if has(git_dir, "rebase-apply").await {
        // `git am` and the apply backend of `git rebase` share the directory.
        return Some(if has(git_dir, "rebase-apply/applying").await {
            GitOperation::Am
        } else {
            GitOperation::Rebase
        });
    }
    for (name, operation) in [
        ("CHERRY_PICK_HEAD", GitOperation::CherryPick),
        ("REVERT_HEAD", GitOperation::Revert),
        ("MERGE_HEAD", GitOperation::Merge),
        ("BISECT_LOG", GitOperation::Bisect),
    ] {
        if has(git_dir, name).await {
            return Some(operation);
        }
    }
    None
}

#[cfg(test)]
#[path = "git_status_tests.rs"]
mod tests;
