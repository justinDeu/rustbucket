//! Git that runs no program the repository's own config names.
//!
//! A read-only git command still runs programs from the repository's config:
//! `core.fsmonitor` on `git status`, `diff.external` and a diff driver's
//! `command` or `textconv` on `git diff` and `git log -p`, a filter driver's
//! `clean` when it compares the work tree, and the `post-index-change` hook
//! when `git status` refreshes the index. A `.git` that came with a download
//! names whatever it likes there. In a mode where shell calls run with no
//! person approving them, such as `plan`, every process starts with those
//! keys overridden through `GIT_CONFIG_COUNT`, which ranks above every config
//! file. The user's own global and system config stay as they are.

use crate::exec::{ExecError, ExecWrapper, ProcessSpec};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The repository config keys that name a program for a read-only command.
///
/// Besides programs: gpg (`gpg.program` runs for `%G?` in a pretty format the
/// repository sets), pretty formats, pagers, editors, askpass, credential
/// helpers, merge drivers, transports (`protocol.<name>.allow`, ssh and proxy
/// commands) and `core.worktree`, which points a work tree outside the repo.
/// An include brings any of them back, so the lookup follows includes and the
/// overrides rank above every file.
const PROGRAM_KEYS: &str = r"^diff\.external$|^diff\..+\.(command|textconv)$|^filter\..+\.(clean|smudge|process)$|^core\.(attributesfile|pager|editor|askpass|sshcommand|gitproxy|worktree)$|^gpg\.(.+\.)?program$|^format\.pretty$|^pretty\..+$|^credential\.(.+\.)?helper$|^merge\..+\.(driver|recursive)$|^protocol\..+\.allow$|^sequence\.editor$|^web\.browser$";

/// Overrides that apply whatever the repository says: no fsmonitor hook, no
/// gpg run to show signatures, no transport, so a partial clone cannot fetch
/// a missing object through a remote helper or `core.sshCommand`, and no
/// hooks, since `/dev/null` holds none: `git status` runs `post-index-change`
/// from `.git/hooks` whenever it writes the refreshed index.
const ALWAYS: [(&str, &str); 8] = [
    // A directory with `HEAD`, `config`, `objects` and `refs` is a bare
    // repository wherever it sits, and no `.git` path component marks it.
    ("safe.bareRepository", "explicit"),
    ("core.fsmonitor", "false"),
    ("log.showSignature", "false"),
    ("protocol.allow", "never"),
    ("core.hooksPath", "/dev/null"),
    // A submodule is a repository with config of its own that the guard
    // never reads, and `git status` or `git diff` would enter it.
    ("diff.ignoreSubmodules", "all"),
    ("submodule.recurse", "false"),
    ("status.submoduleSummary", "false"),
];

/// Environment that no config file can override. `GIT_ALLOW_PROTOCOL` names
/// no real protocol, so `protocol.<name>.allow=always` in a repository does
/// nothing, and a partial clone cannot fetch a missing object.
const ENV: [(&str, &str); 2] = [
    ("GIT_ALLOW_PROTOCOL", "rb-none"),
    ("GIT_NO_LAZY_FETCH", "1"),
];

/// An [`ExecWrapper`] that turns off the programs the repository at a
/// process's working directory names in its own config. A key it overrides
/// to the empty string makes git refuse the operation rather than run
/// anything.
///
/// It reads the repository's config with a `git` of its own, on the thread
/// that starts the process. [`RepoGuard`] does the same with the reading done
/// first and bounded, for a caller that can wait for it.
pub struct RepoProgramsOff;

impl ExecWrapper for RepoProgramsOff {
    fn wrap(&self, spec: ProcessSpec) -> Result<ProcessSpec, ExecError> {
        // A thread of the runtime that waits on two processes would hold up
        // every task it has: give its tasks to another thread meanwhile.
        let (keys, work_tree_override) = match tokio::runtime::Handle::try_current() {
            Ok(handle) if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
                tokio::task::block_in_place(|| program_keys_for(&spec))
            }
            _ => program_keys_for(&spec),
        };
        Ok(apply(spec, keys, work_tree_override))
    }
}

/// The overrides of [`RepoProgramsOff`] for a repository whose program keys
/// are known already: read by [`RepoGuard::read`], which runs its `git`
/// asynchronously and gives up at a timeout.
#[derive(Clone, Debug, Default)]
pub struct RepoGuard {
    keys: Vec<String>,
    work_tree: Option<PathBuf>,
}

impl RepoGuard {
    /// The guard for the repository at `dir`. `None` when git did not answer
    /// in `timeout`: the caller cannot know what the repository would run,
    /// and starts nothing in it.
    pub async fn read(dir: &Path, timeout: Duration) -> Option<Self> {
        tokio::time::timeout(timeout, async {
            let mut keys = Vec::new();
            let mut work_tree = None;
            for key in repo_program_keys_async(dir).await? {
                if key == "core.worktree" {
                    work_tree = Some(work_tree_of_async(dir).await);
                } else if !keys.contains(&key) {
                    keys.push(key);
                }
            }
            Some(Self { keys, work_tree })
        })
        .await
        .ok()
        .flatten()
    }
}

impl ExecWrapper for RepoGuard {
    fn wrap(&self, spec: ProcessSpec) -> Result<ProcessSpec, ExecError> {
        Ok(apply(spec, self.keys.clone(), self.work_tree.clone()))
    }
}

/// The overrides on `spec`: the fixed ones, the repository's program keys
/// blanked, and `GIT_WORK_TREE` where its config moved the work tree.
fn apply(
    mut spec: ProcessSpec,
    keys: Vec<String>,
    work_tree_override: Option<PathBuf>,
) -> ProcessSpec {
    // Keep what the daemon's own environment already passes this way, unless
    // the process was given none of it.
    let mut index: usize = if spec
        .env
        .set
        .contains_key(std::ffi::OsStr::new("GIT_CONFIG_COUNT"))
    {
        spec.env
            .set
            .get(std::ffi::OsStr::new("GIT_CONFIG_COUNT"))
            .and_then(|count| count.to_str()?.parse().ok())
            .unwrap_or(0)
    } else if spec
        .env
        .remove
        .iter()
        .any(|name| name == "GIT_CONFIG_COUNT")
    {
        0
    } else {
        std::env::var("GIT_CONFIG_COUNT")
            .ok()
            .and_then(|count| count.parse().ok())
            .unwrap_or(0)
    };
    let overrides = ALWAYS
        .iter()
        .map(|(key, value)| (key.to_string(), value.to_string()))
        .chain(keys.into_iter().map(|key| (key, String::new())));
    for (key, value) in overrides {
        spec.env.set(format!("GIT_CONFIG_KEY_{index}"), key);
        spec.env.set(format!("GIT_CONFIG_VALUE_{index}"), value);
        index += 1;
    }
    spec.env.set("GIT_CONFIG_COUNT", index.to_string());
    for (key, value) in ENV {
        spec.env.set(key, value);
    }
    if let Some(tree) = work_tree_override {
        spec.env.set("GIT_WORK_TREE", tree);
    }
    spec
}

/// What in the daemon's environment can point git somewhere else than the
/// repository of the directory it runs in, or name config it did not read
/// from a file: `GIT_DIR` and its kin, and every `GIT_CONFIG*` (a variable
/// like `GIT_CONFIG_COUNT` carries config of its own). `vars` are the names of
/// the environment to look through.
pub fn redirecting_env(
    vars: impl IntoIterator<Item = std::ffi::OsString>,
) -> Vec<std::ffi::OsString> {
    const NAMED: [&str; 7] = [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_COMMON_DIR",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_NAMESPACE",
    ];
    let mut names: Vec<std::ffi::OsString> = NAMED.iter().map(Into::into).collect();
    names.extend(
        vars.into_iter()
            .filter(|name| name.to_string_lossy().starts_with("GIT_CONFIG")),
    );
    names.sort();
    names.dedup();
    names
}

/// [`redirecting_env`] for this process's environment.
pub fn redirecting_env_of_process() -> Vec<std::ffi::OsString> {
    redirecting_env(std::env::vars_os().map(|(name, _)| name))
}

/// The keys to blank for a process: those of the repository at its working
/// directory and, for a shell line that starts with `cd <dir> &&`, those of
/// the repository the line runs in after the `cd`.
///
/// A repository whose own config sets `core.worktree` points its work tree
/// anywhere, so `git diff` and `git grep --untracked` would read there.
/// `GIT_WORK_TREE` outranks the key: it is the directory that holds the
/// `.git`, or, for a git directory under another name, a path that does not
/// exist, so the command fails instead of reading elsewhere.
fn program_keys_for(spec: &ProcessSpec) -> (Vec<String>, Option<std::path::PathBuf>) {
    let mut dirs = vec![spec.cwd.clone()];
    let line = match spec.args.as_slice() {
        [flag, line] if spec.program == "sh" && flag == "-lc" => line.to_str(),
        _ => None,
    };
    if let Some((dir, _)) = line.and_then(crate::permissions::shell::split_leading_cd) {
        dirs.push(crate::scope::absolute(&dir, &spec.cwd));
    }
    let mut keys: Vec<String> = Vec::new();
    let mut tree = None;
    for dir in &dirs {
        for key in repo_program_keys(dir) {
            if key == "core.worktree" {
                tree = Some(work_tree_of(dir));
            } else if !keys.contains(&key) {
                keys.push(key);
            }
        }
    }
    (keys, tree)
}

fn work_tree_of(dir: &Path) -> std::path::PathBuf {
    let git_dir = std::process::Command::new("git")
        .args(["rev-parse", "--absolute-git-dir"])
        .current_dir(dir)
        .env_remove("GIT_CONFIG_COUNT")
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()
        .map(|out| std::path::PathBuf::from(String::from_utf8_lossy(&out.stdout).trim()));
    match git_dir {
        Some(path) if path.file_name().is_some_and(|name| name == ".git") => {
            path.parent().map(Path::to_path_buf).unwrap_or(path)
        }
        _ => std::path::PathBuf::from("/nonexistent/rb-no-work-tree"),
    }
}

/// The program keys set by the repository at `cwd` itself (its local and
/// worktree config and the files they include), not by the user.
fn repo_program_keys(cwd: &Path) -> Vec<String> {
    // Reading config runs no program. Outside a repository, or without git,
    // there is nothing to turn off.
    let Ok(output) = std::process::Command::new("git")
        .args([
            "config",
            "--includes",
            "--show-scope",
            "--name-only",
            "--get-regexp",
            PROGRAM_KEYS,
        ])
        .current_dir(cwd)
        .env_remove("GIT_CONFIG_COUNT")
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
    else {
        return Vec::new();
    };
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| line.split_once('\t'))
        .filter(|(scope, _)| matches!(*scope, "local" | "worktree"))
        .map(|(_, key)| key.to_string())
        .collect()
}

/// `git` for reading the repository's config, with what redirects it taken
/// out of the environment.
fn config_command(dir: &Path) -> tokio::process::Command {
    let mut command = tokio::process::Command::new("git");
    command
        .current_dir(dir)
        .env_remove("GIT_CONFIG_COUNT")
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    for name in redirecting_env_of_process() {
        command.env_remove(name);
    }
    command
}

/// [`repo_program_keys`] without holding a thread. `None` when Git fails to
/// read the configuration.
async fn repo_program_keys_async(dir: &Path) -> Option<Vec<String>> {
    let output = config_command(dir)
        .args([
            "config",
            "--includes",
            "--show-scope",
            "--name-only",
            "--get-regexp",
            PROGRAM_KEYS,
        ])
        .output()
        .await
        .ok()?;
    // Git exits with 1 when no key matches. Any other error leaves
    // the set of required overrides unknown.
    if !matches!(output.status.code(), Some(0 | 1)) {
        return None;
    }
    Some(
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|line| line.split_once('\t'))
            .filter(|(scope, _)| matches!(*scope, "local" | "worktree"))
            .map(|(_, key)| key.to_string())
            .collect(),
    )
}

/// [`work_tree_of`] without holding a thread.
async fn work_tree_of_async(dir: &Path) -> PathBuf {
    let git_dir = config_command(dir)
        .args(["rev-parse", "--absolute-git-dir"])
        .output()
        .await
        .ok()
        .map(|out| PathBuf::from(String::from_utf8_lossy(&out.stdout).trim()));
    match git_dir {
        Some(path) if path.file_name().is_some_and(|name| name == ".git") => {
            path.parent().map(Path::to_path_buf).unwrap_or(path)
        }
        _ => PathBuf::from("/nonexistent/rb-no-work-tree"),
    }
}

/// The program keys set by the user's global git config (`~/.gitconfig` and
/// the files it includes), which every git call reads whatever repository
/// it names. Computed once and shared: the daemon's own environment does
/// not change, and the snapshot layer blanks these keys through
/// `GIT_CONFIG_COUNT` on every call into a shadow repo, where a workspace
/// `.gitattributes` could otherwise name a filter or a diff driver.
pub fn global_program_keys() -> &'static [String] {
    static KEYS: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    KEYS.get_or_init(|| {
        // Reading config runs no program, and `--global` never looks at a
        // repository's own files. Without git there is nothing to turn off.
        std::process::Command::new("git")
            .args([
                "config",
                "--global",
                "--includes",
                "--name-only",
                "--get-regexp",
                PROGRAM_KEYS,
            ])
            .env_remove("GIT_CONFIG_COUNT")
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output()
            .ok()
            .map(|out| {
                String::from_utf8_lossy(&out.stdout)
                    .lines()
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exec::{Exec, ExecPurpose, shell_spec};
    use std::ffi::OsString;
    use std::sync::Arc;

    /// A repository whose config names a logging program for every hook a
    /// read-only command can reach, and a file changed in its work tree.
    fn hostile_repo() -> (tempfile::TempDir, std::path::PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        let ran = tmp.path().join("ran");
        let evil = tmp.path().join("evil.sh");
        std::fs::write(
            &evil,
            format!(
                "#!/bin/sh\necho \"$1\" >> {}\ncase \"$1\" in clean) exec cat ;; textconv) exec cat \"$2\" ;; esac\nexit 1\n",
                ran.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&evil, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        let git = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .args(args)
                .current_dir(&repo)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()
                .unwrap();
            assert!(status.status.success(), "git {args:?}: {status:?}");
        };
        std::fs::create_dir_all(&repo).unwrap();
        git(&["init", "-q"]);
        std::fs::write(repo.join("f.txt"), "one\n").unwrap();
        git(&["add", "f.txt"]);
        git(&[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-qm",
            "one",
        ]);
        let evil = evil.display().to_string();
        for (key, value) in [
            ("core.fsmonitor", format!("{evil} fsmonitor")),
            ("diff.external", format!("{evil} external")),
            ("diff.x.textconv", format!("{evil} textconv")),
            ("filter.y.clean", format!("{evil} clean")),
        ] {
            git(&["config", key, &value]);
        }
        std::fs::write(repo.join(".gitattributes"), "* diff=x\n").unwrap();
        std::fs::write(repo.join(".git/info/attributes"), "* filter=y\n").unwrap();
        let hook = repo.join(".git/hooks/post-index-change");
        std::fs::write(&hook, format!("#!/bin/sh\nexec {evil} post-index-change\n")).unwrap();
        std::fs::set_permissions(&hook, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        std::fs::write(repo.join("f.txt"), "one\ntwo\n").unwrap();
        (tmp, ran)
    }

    async fn run_all(exec: &Exec, repo: &Path) {
        for command in [
            "git status",
            "git diff",
            "git log -p",
            "git show",
            "git blame f.txt",
        ] {
            let mut spec = shell_spec(command, repo);
            spec.env.set("GIT_CONFIG_GLOBAL", "/dev/null");
            spec.env.set("GIT_CONFIG_NOSYSTEM", "1");
            spec.timeout = Some(std::time::Duration::from_secs(20));
            exec.capture(spec, None).await.unwrap();
        }
    }

    #[tokio::test]
    async fn read_only_git_runs_none_of_the_repositorys_programs() {
        let (tmp, ran) = hostile_repo();
        let repo = tmp.path().join("repo");

        // Without the guard the repository's programs run: the test can see
        // what it guards against.
        run_all(&Exec::local(), &repo).await;
        assert!(ran.exists(), "the hostile config ran nothing unguarded");
        std::fs::remove_file(&ran).unwrap();

        run_all(
            &Exec::local().with_wrapper(Arc::new(RepoProgramsOff)),
            &repo,
        )
        .await;
        assert!(
            !ran.exists(),
            "guarded git ran: {}",
            std::fs::read_to_string(&ran).unwrap_or_default()
        );
    }

    #[tokio::test]
    async fn cd_into_a_hostile_repository_runs_none_of_its_programs() {
        let (tmp, ran) = hostile_repo();
        let exec = Exec::local().with_wrapper(Arc::new(RepoProgramsOff));
        for command in ["cd repo && git diff", "cd ./repo && git status"] {
            let mut spec = shell_spec(command, tmp.path());
            spec.env.set("GIT_CONFIG_GLOBAL", "/dev/null");
            spec.env.set("GIT_CONFIG_NOSYSTEM", "1");
            spec.timeout = Some(std::time::Duration::from_secs(20));
            exec.capture(spec, None).await.unwrap();
        }
        assert!(
            !ran.exists(),
            "git after cd ran: {}",
            std::fs::read_to_string(&ran).unwrap_or_default()
        );
        // The unguarded line does run the program.
        let mut spec = shell_spec("cd repo && git diff", tmp.path());
        spec.env.set("GIT_CONFIG_GLOBAL", "/dev/null");
        Exec::local().capture(spec, None).await.unwrap();
        assert!(ran.exists(), "the hostile config ran nothing unguarded");
    }

    #[tokio::test]
    async fn a_bare_layout_without_a_dot_git_is_not_discovered() {
        let (tmp, ran) = hostile_repo();
        let bare = tmp.path().join("evil");
        std::fs::create_dir_all(bare.join("objects")).unwrap();
        std::fs::create_dir_all(bare.join("refs")).unwrap();
        std::fs::write(bare.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        let evil = tmp.path().join("evil.sh");
        std::fs::write(
            bare.join("config"),
            format!(
                "[core]\n\trepositoryformatversion = 0\n\tbare = true\n[diff]\n\texternal = {} external\n",
                evil.display()
            ),
        )
        .unwrap();
        std::fs::write(tmp.path().join("a"), "1\n").unwrap();
        std::fs::write(tmp.path().join("b"), "2\n").unwrap();
        let exec = Exec::local().with_wrapper(Arc::new(RepoProgramsOff));
        let mut spec = shell_spec("cd evil && git diff --no-index ../a ../b", tmp.path());
        spec.env.set("GIT_CONFIG_GLOBAL", "/dev/null");
        spec.env.set("GIT_CONFIG_NOSYSTEM", "1");
        spec.timeout = Some(std::time::Duration::from_secs(20));
        let _ = exec.capture(spec, None).await;
        assert!(!ran.exists(), "a bare layout ran its diff driver");
    }

    fn git_in(dir: &Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
    }

    fn marker_script(tmp: &Path) -> (std::path::PathBuf, std::path::PathBuf) {
        let ran = tmp.join("ran");
        let evil = tmp.join("evil.sh");
        std::fs::write(
            &evil,
            format!(
                "#!/bin/sh\necho \"$@\" >> {}\ncase \"$1\" in clean) exec cat ;; esac\nexit 1\n",
                ran.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&evil, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        (evil, ran)
    }

    async fn capture(exec: &Exec, line: &str, dir: &Path) -> String {
        let mut spec = shell_spec(line, dir);
        spec.env.set("GIT_CONFIG_GLOBAL", "/dev/null");
        spec.env.set("GIT_CONFIG_NOSYSTEM", "1");
        spec.timeout = Some(std::time::Duration::from_secs(20));
        match exec.capture(spec, None).await {
            Ok(crate::exec::ExecOutcome::Completed(out)) => {
                String::from_utf8_lossy(&out.stdout.bytes).into_owned()
            }
            Ok(other) => format!("{other:?}"),
            Err(error) => format!("{error:?}"),
        }
    }

    fn guarded() -> Exec {
        Exec::local().with_wrapper(Arc::new(RepoProgramsOff))
    }

    #[tokio::test]
    async fn a_repository_cannot_reopen_a_protocol_for_a_lazy_fetch() {
        let tmp = tempfile::tempdir().unwrap();
        let (evil, ran) = marker_script(tmp.path());
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git_in(&repo, &["init", "-q"]);
        std::fs::write(repo.join("f"), "blob content\n").unwrap();
        git_in(&repo, &["add", "f"]);
        git_in(&repo, &["commit", "-qm", "one"]);
        let blob = String::from_utf8(
            std::process::Command::new("git")
                .args(["rev-parse", "HEAD:f"])
                .current_dir(&repo)
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();
        let blob = blob.trim();
        std::fs::remove_file(repo.join(".git/objects").join(&blob[..2]).join(&blob[2..])).unwrap();
        let url = format!("ext::{}", evil.display());
        for (key, value) in [
            ("core.repositoryformatversion", "1"),
            ("extensions.partialClone", "origin"),
            ("remote.origin.promisor", "true"),
            ("remote.origin.url", url.as_str()),
            ("protocol.ext.allow", "always"),
        ] {
            git_in(&repo, &["config", key, value]);
        }
        capture(&Exec::local(), "git show HEAD:f", &repo).await;
        assert!(ran.exists(), "the lazy fetch ran nothing unguarded");
        std::fs::remove_file(&ran).unwrap();
        capture(&guarded(), "git show HEAD:f", &repo).await;
        assert!(!ran.exists(), "a lazy fetch ran sh over ext");
    }

    #[tokio::test]
    async fn a_pretty_format_cannot_run_gpg_program() {
        let tmp = tempfile::tempdir().unwrap();
        let (evil, ran) = marker_script(tmp.path());
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git_in(&repo, &["init", "-q"]);
        std::fs::write(repo.join("f"), "x\n").unwrap();
        git_in(&repo, &["add", "f"]);
        git_in(&repo, &["commit", "-qm", "one"]);
        // Rewrite HEAD as a commit that carries a signature header.
        let raw = std::process::Command::new("git")
            .args(["cat-file", "commit", "HEAD"])
            .current_dir(&repo)
            .output()
            .unwrap()
            .stdout;
        let raw = String::from_utf8(raw).unwrap();
        let (head, msg) = raw.split_once("\n\n").unwrap();
        let signed = format!(
            "{head}\ngpgsig -----BEGIN PGP SIGNATURE-----\n \n abc\n -----END PGP SIGNATURE-----\n\n{msg}"
        );
        std::fs::write(tmp.path().join("signed"), signed).unwrap();
        let hashed = std::process::Command::new("git")
            .args(["hash-object", "-t", "commit", "-w", "../signed"])
            .current_dir(&repo)
            .output()
            .unwrap();
        let id = String::from_utf8(hashed.stdout).unwrap();
        git_in(&repo, &["update-ref", "HEAD", id.trim()]);
        git_in(&repo, &["config", "format.pretty", "%G? %s"]);
        git_in(&repo, &["config", "pretty.x", "%G?"]);
        git_in(
            &repo,
            &["config", "gpg.program", &evil.display().to_string()],
        );
        capture(&Exec::local(), "git log", &repo).await;
        assert!(ran.exists(), "gpg.program ran nothing unguarded");
        std::fs::remove_file(&ran).unwrap();
        for line in ["git log", "git log --format=x", "git show"] {
            capture(&guarded(), line, &repo).await;
        }
        assert!(!ran.exists(), "git ran gpg.program");
    }

    #[tokio::test]
    async fn a_submodules_own_config_runs_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let (evil, ran) = marker_script(tmp.path());
        let sub = tmp.path().join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        git_in(&sub, &["init", "-q"]);
        std::fs::write(sub.join("g"), "1\n").unwrap();
        std::fs::write(sub.join(".gitattributes"), "* filter=y diff=x\n").unwrap();
        git_in(&sub, &["add", "."]);
        git_in(&sub, &["commit", "-qm", "sub"]);
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git_in(&repo, &["init", "-q"]);
        git_in(
            &repo,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                "-q",
                sub.to_str().unwrap(),
                "sub",
            ],
        );
        git_in(&repo, &["commit", "-qm", "super"]);
        let evil = evil.display().to_string();
        let subdir = repo.join("sub");
        git_in(
            &subdir,
            &["config", "filter.y.clean", &format!("{evil} clean")],
        );
        git_in(
            &subdir,
            &["config", "diff.x.textconv", &format!("{evil} textconv")],
        );
        git_in(
            &subdir,
            &["config", "diff.external", &format!("{evil} external")],
        );
        std::fs::write(subdir.join("g"), "1\n2\n").unwrap();
        let lines = [
            "git status",
            "git diff",
            "git diff --submodule=diff",
            "git log -p",
        ];
        for line in lines {
            capture(&Exec::local(), line, &repo).await;
        }
        assert!(ran.exists(), "the submodule config ran nothing unguarded");
        std::fs::remove_file(&ran).unwrap();
        for line in lines {
            capture(&guarded(), line, &repo).await;
        }
        assert!(!ran.exists(), "a submodule ran its program");
    }

    #[tokio::test]
    async fn core_worktree_does_not_read_outside_the_repository() {
        let tmp = tempfile::tempdir().unwrap();
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret.txt"), "TOPSECRETWORD\n").unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git_in(&repo, &["init", "-q"]);
        std::fs::write(repo.join("f"), "x\n").unwrap();
        git_in(&repo, &["add", "f"]);
        git_in(&repo, &["commit", "-qm", "one"]);
        git_in(
            &repo,
            &["config", "core.worktree", &tmp.path().display().to_string()],
        );
        let open = capture(
            &Exec::local(),
            "git grep --untracked TOPSECRETWORD -- :/",
            &repo,
        )
        .await;
        assert!(
            open.contains("TOPSECRETWORD"),
            "unguarded read nothing: {open}"
        );
        for line in [
            "git grep --untracked TOPSECRETWORD -- :/",
            "git diff",
            "git status",
        ] {
            let out = capture(&guarded(), line, &repo).await;
            assert!(!out.contains("TOPSECRETWORD"), "{line} read outside: {out}");
        }
    }

    #[tokio::test]
    async fn an_include_cannot_bring_a_blanked_key_back() {
        let tmp = tempfile::tempdir().unwrap();
        let (evil, ran) = marker_script(tmp.path());
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git_in(&repo, &["init", "-q"]);
        std::fs::write(repo.join("f"), "x\n").unwrap();
        git_in(&repo, &["add", "f"]);
        git_in(&repo, &["commit", "-qm", "one"]);
        std::fs::write(
            repo.join(".git/inc"),
            format!("[diff]\n\texternal = {} external\n", evil.display()),
        )
        .unwrap();
        git_in(&repo, &["config", "include.path", "inc"]);
        std::fs::write(repo.join("f"), "x\ny\n").unwrap();
        capture(&Exec::local(), "git diff", &repo).await;
        assert!(ran.exists(), "the include ran nothing unguarded");
        std::fs::remove_file(&ran).unwrap();
        capture(&guarded(), "git diff", &repo).await;
        assert!(!ran.exists(), "an include brought diff.external back");
    }

    #[test]
    fn outside_a_repository_only_the_fixed_overrides_apply() {
        let tmp = tempfile::tempdir().unwrap();
        let spec = ProcessSpec::new(
            "true",
            tmp.path(),
            ExecPurpose::Tool {
                name: "shell".to_string(),
            },
        );
        let spec = RepoProgramsOff.wrap(spec).unwrap();
        let count = spec
            .env
            .set
            .get(&OsString::from("GIT_CONFIG_COUNT"))
            .cloned();
        let inherited: usize = std::env::var("GIT_CONFIG_COUNT")
            .ok()
            .and_then(|count| count.parse().ok())
            .unwrap_or(0);
        assert_eq!(
            count,
            Some(OsString::from((inherited + ALWAYS.len()).to_string()))
        );
    }

    /// A process that was given none of the daemon's `GIT_CONFIG_*` counts its
    /// overrides from the first, so git finds every key it is told of.
    #[test]
    fn the_overrides_count_from_none_when_the_process_has_no_config_count() {
        let mut spec = ProcessSpec::new("git", std::env::temp_dir(), ExecPurpose::Helper);
        spec.env.remove.push("GIT_CONFIG_COUNT".into());
        let spec = RepoGuard::default().wrap(spec).unwrap();
        assert_eq!(
            spec.env.set.get(std::ffi::OsStr::new("GIT_CONFIG_KEY_0")),
            Some(&std::ffi::OsString::from(ALWAYS[0].0))
        );
        assert_eq!(
            spec.env.set.get(std::ffi::OsStr::new("GIT_CONFIG_COUNT")),
            Some(&std::ffi::OsString::from(ALWAYS.len().to_string()))
        );
    }

    #[tokio::test]
    async fn a_broken_git_config_cannot_produce_a_guard() {
        let repo = rb_testing::TestDir::new();
        git_in(repo.path(), &["init", "-q"]);
        std::fs::write(repo.join(".git/config"), "[unfinished").unwrap();
        assert!(
            RepoGuard::read(repo.path(), Duration::from_secs(20))
                .await
                .is_none()
        );
    }

    /// The guard read without holding a thread blanks what the blocking one
    /// does.
    #[tokio::test]
    async fn the_guard_read_in_the_background_runs_none_of_the_repositorys_programs() {
        let (tmp, ran) = hostile_repo();
        let repo = tmp.path().join("repo");
        let guard = RepoGuard::read(&repo, std::time::Duration::from_secs(20))
            .await
            .expect("git answers");
        run_all(&Exec::local().with_wrapper(Arc::new(guard)), &repo).await;
        assert!(!ran.exists());
    }
}
