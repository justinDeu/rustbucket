//! A child on its own branch of the project's real Git repository.
//!
//! Git owns the branch and its index. Unlike a shadow snapshot, a project
//! worktree is never staged, force-removed or reset by the engine.

use crate::exec::{Exec, ExecOutcome, ExecPurpose, ProcessSpec};
use crate::git_guard::{RepoGuard, redirecting_env_of_process};
use crate::snapshots::{FileChange, WorktreeDiff, parse_worktree_diff};
use anyhow::{Context, Result, bail, ensure};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// The branch and repository identity saved across turns and daemon restarts.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ProjectWorktree {
    pub branch: String,
    common_dir: PathBuf,
}

/// Internal Git operations respect the host's Exec and cannot run project
/// hooks, filters, fsmonitor or fetches. Leave the user's index alone.
struct Git<'a> {
    exec: Exec,
    root: &'a Path,
}

impl<'a> Git<'a> {
    async fn at(exec: &Exec, root: &'a Path) -> Result<Self> {
        let guard = RepoGuard::read(root, crate::git_status::GIT_TIMEOUT)
            .await
            .context("could not read the repository configuration")?;
        Ok(Self {
            exec: exec.clone().with_wrapper(Arc::new(guard)),
            root,
        })
    }

    async fn run(&self, args: &[&str]) -> Result<String> {
        let mut spec = ProcessSpec::new("git", self.root, ExecPurpose::Helper)
            .args(
                ["--no-optional-locks", "-c", "maintenance.auto=false"]
                    .into_iter()
                    .chain(args.iter().copied()),
            )
            .timeout(Duration::from_secs(60))
            .max_output_bytes(8 * 1024 * 1024);
        spec.env.remove = redirecting_env_of_process();
        spec.env.set("GIT_TERMINAL_PROMPT", "0");
        spec.env.set("GIT_CONFIG_NOSYSTEM", "1");
        spec.env.set("GIT_CONFIG_GLOBAL", "/dev/null");
        // Keep the pipe buffers off the nested spawn future, as the
        // snapshot Git helpers do. A foreground child runs on the
        // parent's tool-executor stack, including the final diff.
        let ExecOutcome::Completed(output) = Box::pin(self.exec.capture(spec, None)).await? else {
            bail!("git {} did not finish", args[0]);
        };
        ensure!(
            output.exit.success(),
            "git {} failed: {}",
            args[0],
            output.stderr.text()
        );
        ensure!(
            !output.stdout.truncated,
            "git {} output exceeded 8 MiB",
            args[0]
        );
        Ok(String::from_utf8_lossy(&output.stdout.bytes).into_owned())
    }

    /// Resolve the root, common repository and starting commit together.
    /// A project opened below the repository root must not gain write
    /// access to a checkout that also contains its siblings.
    async fn identity(&self) -> Result<(PathBuf, String)> {
        let output = self
            .run(&[
                "rev-parse",
                "--path-format=absolute",
                "--show-toplevel",
                "--git-common-dir",
                "--verify",
                "HEAD^{commit}",
            ])
            .await
            .context("project_worktree needs a Git checkout with a commit")?;
        let lines: Vec<_> = output.lines().collect();
        let [root, common, commit] = lines.as_slice() else {
            bail!("could not identify the project worktree");
        };
        ensure!(
            Path::new(root) == self.root,
            "project_worktree requires a session at the Git repository root"
        );
        ensure!(is_oid(commit), "invalid Git commit");
        Ok((Path::new(common).canonicalize()?, (*commit).to_owned()))
    }
}

fn is_oid(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.bytes().all(|b| b.is_ascii_hexdigit())
}

impl ProjectWorktree {
    /// Branch from the exact HEAD read above. Neither the parent's staged
    /// changes nor its untracked or ignored files are part of that commit.
    pub async fn create(
        exec: &Exec,
        source: &Path,
        dir: &Path,
        child: &str,
    ) -> Result<(Self, String)> {
        ensure!(
            !dir.try_exists()?,
            "project worktree destination already exists"
        );
        let git = Git::at(exec, source).await?;
        let (common_dir, base) = git.identity().await?;
        let branch = format!("rustbucket/{child}");
        git.run(&[
            "worktree",
            "add",
            "--quiet",
            "--no-track",
            "-b",
            &branch,
            "--",
            dir.to_str().context("worktree path is not UTF-8")?,
            &base,
        ])
        .await?;
        Ok((Self { branch, common_dir }, base))
    }

    /// Never follow a moved directory, a switched branch or a replaced
    /// checkout when resuming a session or collecting its changes.
    async fn checked<'a>(&self, exec: &Exec, dir: &'a Path) -> Result<Git<'a>> {
        ensure!(
            dir.canonicalize()? == dir && dir.join(".git").symlink_metadata()?.is_file(),
            "project worktree moved"
        );
        let git = Git::at(exec, dir).await?;
        let (common, _) = git.identity().await?;
        ensure!(
            common == self.common_dir,
            "project worktree repository changed"
        );
        let head = git.run(&["symbolic-ref", "HEAD"]).await?;
        ensure!(
            head.trim_end() == format!("refs/heads/{}", self.branch),
            "project worktree changed branches, expected {}",
            self.branch
        );
        Ok(git)
    }

    pub async fn verify(&self, exec: &Exec, dir: &Path) -> Result<()> {
        self.checked(exec, dir).await?;
        Ok(())
    }

    /// A read-only diff against the original commit includes later commits,
    /// staged and unstaged changes. List untracked files separately so even
    /// an uncommitted run can be inspected without touching its index.
    pub async fn changes(&self, exec: &Exec, dir: &Path, base: &str) -> Result<WorktreeDiff> {
        ensure!(is_oid(base), "invalid project worktree base");
        let git = self.checked(exec, dir).await?;
        let args = |kind| {
            [
                "diff",
                kind,
                "--no-renames",
                "--no-ext-diff",
                "--no-textconv",
                "-z",
                base,
                "--",
            ]
        };
        let raw = git.run(&args("--raw")).await?;
        let counts = git.run(&args("--numstat")).await?;
        let mut files: BTreeMap<_, _> = parse_worktree_diff(&counts, &raw, &[], &mut Vec::new())
            .into_iter()
            .map(|file| (file.path.clone(), file))
            .collect();
        let untracked = git
            .run(&["ls-files", "-z", "--others", "--exclude-standard"])
            .await?;
        for path in untracked.split_terminator('\0') {
            let status = if files.contains_key(path) {
                "modified"
            } else {
                "added"
            };
            files.insert(
                path.to_owned(),
                FileChange {
                    path: path.to_owned(),
                    status,
                    added: None,
                    removed: None,
                    mode_changed: false,
                },
            );
        }
        Ok(WorktreeDiff {
            files: files.into_values().collect(),
            ..Default::default()
        })
    }

    /// Detach only a clean checkout. Keep ignored files, too, and leave
    /// every branch (including its commits) available for a merge or MR.
    pub async fn remove_clean(&self, exec: &Exec, source: &Path, dir: &Path) -> Result<()> {
        let git = self.checked(exec, dir).await?;
        let status = git
            .run(&[
                "status",
                "--porcelain",
                "-z",
                "--ignored",
                "--untracked-files=all",
            ])
            .await?;
        ensure!(status.is_empty(), "project worktree contains local files");
        // A clean status can hide edits to paths marked assume-unchanged
        // or skip-worktree. A checkout with either flag belongs to the user.
        let tracked = git.run(&["ls-files", "-v", "-z"]).await?;
        ensure!(
            tracked
                .split_terminator('\0')
                .all(|entry| entry.starts_with("H ")),
            "project worktree has masked index entries"
        );
        let origin = Git::at(exec, source).await?;
        ensure!(
            origin.identity().await?.0 == self.common_dir,
            "project repository changed"
        );
        origin
            .run(&[
                "worktree",
                "remove",
                "--",
                dir.to_str().context("worktree path is not UTF-8")?,
            ])
            .await?;
        Ok(())
    }
}
