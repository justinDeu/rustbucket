//! The environment block: facts about where the session runs.
//!
//! The probes are the mechanism and stay here. The block's text is the
//! runtime's `prompt` component's (`rb/prompt/env.lua`), which gets the
//! facts as `ctx.env`. [`format_env_block`] is the built-in copy that
//! assembly uses when the component is off or failed, and makes the same
//! bytes.
//!
//! This is the one part of the system prompt that differs between two
//! sessions in the same project (branch, date), so the assembler puts it last
//! and keeps it out of the cached prefix. It states the date without a time
//! of day: a clock in the prompt changes its bytes on every request and
//! defeats prompt caching.

use super::sections::EnvOptions;
use std::path::Path;
use std::process::Stdio;
use tokio::process::Command;

/// What the probes found. A fact whose option is off is `None`, and was not
/// probed.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct EnvFacts {
    pub cwd: String,
    pub platform: Option<&'static str>,
    pub arch: Option<&'static str>,
    pub os_version: Option<String>,
    pub is_git: Option<bool>,
    pub git_branch: Option<String>,
    pub is_worktree: bool,
    pub date: Option<String>,
}

pub fn format_env_block(facts: &EnvFacts) -> String {
    let mut lines = Vec::with_capacity(10);
    lines.push("<env>".to_string());
    lines.push(format!("Working directory: {}", facts.cwd));
    if let Some(platform) = facts.platform {
        lines.push(format!("Platform: {platform}"));
    }
    if let Some(arch) = facts.arch {
        lines.push(format!("Architecture: {arch}"));
    }
    if let Some(os) = &facts.os_version {
        lines.push(format!("OS Version: {os}"));
    }
    if let Some(is_git) = facts.is_git {
        lines.push(format!(
            "Is git repo: {}",
            if is_git { "Yes" } else { "No" }
        ));
    }
    if let Some(branch) = &facts.git_branch {
        lines.push(format!("Git branch: {branch}"));
    }
    if let Some(date) = &facts.date {
        lines.push(format!("Today's date: {date}"));
    }
    lines.push("</env>".to_string());
    // The block is assembled once per session, so the model has to know that
    // the branch and the date can be out of date later in a long session.
    lines.push(
        "This block was captured when the session started and does not update. Run a command \
         when you need the current branch, date, or time."
            .to_string(),
    );
    if facts.is_worktree {
        lines.push(
            "The working directory is a linked git worktree. Its files are here, and the \
             repository's other worktrees are separate checkouts. Run commands from here."
                .to_string(),
        );
    }
    lines.join("\n")
}

/// Probe the facts `options` asks for, at once.
pub async fn gather_env_facts(cwd: &Path, options: &EnvOptions) -> EnvFacts {
    let git = options.git.then_some(cwd);
    let (os_version, date, git_check, git_branch, git_dirs) = tokio::join!(
        probe(options.platform, "uname", &["-sr"], None),
        // The local date: the day the user is living in, and the day their
        // shell and `git log` show.
        probe(options.date, "date", &["+%Y-%m-%d"], None),
        probe_git(git, &["rev-parse", "--is-inside-work-tree"]),
        probe_git(git, &["rev-parse", "--abbrev-ref", "HEAD"]),
        probe_git(
            git,
            &[
                "rev-parse",
                "--path-format=absolute",
                "--git-dir",
                "--git-common-dir"
            ],
        ),
    );

    let is_git = git_check.as_deref() == Some("true");
    EnvFacts {
        cwd: cwd.display().to_string(),
        platform: options.platform.then_some(std::env::consts::OS),
        arch: options.platform.then_some(std::env::consts::ARCH),
        os_version,
        is_git: options.git.then_some(is_git),
        git_branch: if is_git { git_branch } else { None },
        is_worktree: is_git && git_dirs.as_deref().is_some_and(is_linked_worktree),
        date,
    }
}

/// `prog args` when `on`, and nothing otherwise.
async fn probe(on: bool, prog: &str, args: &[&str], cwd: Option<&Path>) -> Option<String> {
    if !on {
        return None;
    }
    run_cmd(prog, args, cwd).await
}

/// `git args` in `cwd`, when git is probed.
async fn probe_git(cwd: Option<&Path>, args: &[&str]) -> Option<String> {
    run_cmd("git", args, Some(cwd?)).await
}

/// Decide from `git rev-parse --path-format=absolute --git-dir --git-common-dir`
/// whether the directory is a linked worktree.
///
/// The two directories are the same in a repository's main checkout, at any
/// depth. In a linked worktree the git dir is `<common>/worktrees/<name>`.
/// Comparing the relative forms does not work: from a subdirectory of an
/// ordinary repository git prints an absolute git dir next to a relative
/// common dir, and the two look different.
///
/// A git older than 2.31 does not know `--path-format` and echoes the flag
/// back as a line of output, so only the last two lines count, and both have
/// to be absolute before they are compared.
fn is_linked_worktree(git_dirs: &str) -> bool {
    let mut lines = git_dirs.lines().rev();
    let (Some(common_dir), Some(git_dir)) = (lines.next(), lines.next()) else {
        return false;
    };
    let (common_dir, git_dir) = (Path::new(common_dir.trim()), Path::new(git_dir.trim()));
    common_dir.is_absolute() && git_dir.is_absolute() && common_dir != git_dir
}

/// The local date, `YYYY-MM-DD`, as the user's shell shows it. Empty when
/// it cannot be read.
pub async fn local_date() -> String {
    run_cmd("date", &["+%Y-%m-%d"], None)
        .await
        .unwrap_or_default()
}

async fn run_cmd(prog: &str, args: &[&str], cwd: Option<&Path>) -> Option<String> {
    let mut cmd = Command::new(prog);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    let out = cmd.output().await.ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8(out.stdout).ok()?;
    let trimmed = s.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_facts() -> EnvFacts {
        EnvFacts {
            cwd: "/home/u/proj".to_string(),
            platform: Some("linux"),
            arch: Some("x86_64"),
            os_version: Some("Linux 6.19.0".to_string()),
            is_git: Some(true),
            git_branch: Some("main".to_string()),
            is_worktree: false,
            date: Some("2026-05-17".to_string()),
        }
    }

    #[test]
    fn formats_full_block() {
        let out = format_env_block(&base_facts());
        let expected = "<env>\n\
            Working directory: /home/u/proj\n\
            Platform: linux\n\
            Architecture: x86_64\n\
            OS Version: Linux 6.19.0\n\
            Is git repo: Yes\n\
            Git branch: main\n\
            Today's date: 2026-05-17\n\
            </env>\n\
            This block was captured when the session started and does not update. \
            Run a command when you need the current branch, date, or time.";
        assert_eq!(out, expected);
    }

    #[test]
    fn omits_optional_fields_when_missing() {
        let facts = EnvFacts {
            os_version: None,
            git_branch: None,
            date: None,
            ..base_facts()
        };
        let out = format_env_block(&facts);
        assert!(!out.contains("OS Version"));
        assert!(!out.contains("Git branch"));
        assert!(!out.contains("Today's date"));
        assert!(out.contains("Working directory: /home/u/proj"));
        assert!(out.contains("Is git repo: Yes"));
    }

    #[test]
    fn reports_no_git_when_not_repo() {
        let facts = EnvFacts {
            is_git: Some(false),
            git_branch: None,
            ..base_facts()
        };
        let out = format_env_block(&facts);
        assert!(out.contains("Is git repo: No"));
        assert!(!out.contains("Git branch"));
    }

    #[test]
    fn appends_worktree_note_after_env_close() {
        let facts = EnvFacts {
            is_worktree: true,
            ..base_facts()
        };
        let out = format_env_block(&facts);
        let close_idx = out.find("</env>").expect("has close tag");
        let note_idx = out.find("linked git worktree").expect("has worktree note");
        assert!(note_idx > close_idx);
    }

    /// The block must not carry a time of day. A clock changes the bytes of
    /// the system prompt on every request, which makes every request a cache
    /// write and never a cache read.
    #[tokio::test]
    async fn gathered_block_has_a_date_and_no_time_of_day() {
        let dir = tempfile::tempdir().expect("tempdir");
        let facts = gather_env_facts(dir.path(), &EnvOptions::default()).await;
        let date = facts.date.as_deref().expect("`date` is available");
        let bytes = date.as_bytes();
        assert_eq!(bytes.len(), 10, "expected YYYY-MM-DD, got {date:?}");
        for (i, b) in bytes.iter().enumerate() {
            if i == 4 || i == 7 {
                assert_eq!(*b, b'-', "expected YYYY-MM-DD, got {date:?}");
            } else {
                assert!(b.is_ascii_digit(), "expected YYYY-MM-DD, got {date:?}");
            }
        }

        let block = format_env_block(&facts);
        assert!(!block.contains("Current time"), "{block}");
        // Nothing follows the date on its line: no clock, no zone.
        let date_line = block
            .lines()
            .find(|l| l.starts_with("Today's date: "))
            .expect("date line");
        assert_eq!(date_line, format!("Today's date: {date}"));
    }

    #[test]
    fn linked_worktree_is_told_from_the_main_checkout_by_absolute_git_dirs() {
        assert!(is_linked_worktree(
            "/repo/.git/worktrees/feature\n/repo/.git"
        ));
        assert!(is_linked_worktree(
            "/work/proj/.bare/worktrees/main\n/work/proj/.bare"
        ));
        assert!(!is_linked_worktree("/repo/.git\n/repo/.git"));
    }

    /// A git that predates `--path-format` echoes the flag and prints
    /// relative paths. From a subdirectory those are an absolute git dir and
    /// a relative common dir, which must not be read as a linked worktree.
    #[test]
    fn output_of_an_old_git_is_not_read_as_a_linked_worktree() {
        assert!(!is_linked_worktree(
            "--path-format=absolute\n/repo/.git\n../../.git"
        ));
        assert!(!is_linked_worktree("--path-format=absolute\n.git\n.git"));
        assert!(!is_linked_worktree("/repo/.git"));
        assert!(!is_linked_worktree(""));
    }

    /// Fail the test, naming the prerequisite, when `git` does not run.
    fn require_git() {
        let ran = std::process::Command::new("git")
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success());
        assert!(ran, "this test needs `git` installed and on PATH");
    }

    fn git(dir: &Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            // Keep the user's and the system's git config out of the test.
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .output()
            .expect("run git");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// Regression: a session started in a subdirectory of an ordinary
    /// repository was told it sat in a git worktree, because the relative
    /// common dir git prints there (`../.git`) is not the literal `.git`.
    #[tokio::test]
    async fn subdirectory_of_a_plain_repo_is_not_a_worktree() {
        require_git();
        let tmp = tempfile::tempdir().expect("tempdir");
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(repo.join("src/deep")).expect("mkdir");
        git(&repo, &["init", "-q"]);

        let top = gather_env_facts(&repo, &EnvOptions::default()).await;
        assert_eq!(top.is_git, Some(true));
        assert!(!top.is_worktree, "repo root is the main checkout");

        let sub = gather_env_facts(&repo.join("src/deep"), &EnvOptions::default()).await;
        assert_eq!(sub.is_git, Some(true));
        assert!(
            !sub.is_worktree,
            "a subdirectory is still the main checkout"
        );
    }

    #[tokio::test]
    async fn linked_worktree_is_reported_at_any_depth() {
        require_git();
        let tmp = tempfile::tempdir().expect("tempdir");
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).expect("mkdir");
        git(&repo, &["init", "-q"]);
        git(
            &repo,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.invalid",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "init",
            ],
        );
        let linked = tmp.path().join("linked");
        git(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                linked.to_str().expect("utf-8 path"),
                "-b",
                "feature",
            ],
        );
        std::fs::create_dir_all(linked.join("src")).expect("mkdir");

        let top = gather_env_facts(&linked, &EnvOptions::default()).await;
        assert!(top.is_worktree);
        assert_eq!(top.git_branch.as_deref(), Some("feature"));

        let sub = gather_env_facts(&linked.join("src"), &EnvOptions::default()).await;
        assert!(sub.is_worktree);
    }
}
