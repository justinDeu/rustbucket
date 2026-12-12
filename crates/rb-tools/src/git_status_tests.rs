use super::*;
use crate::exec::{
    BoxRead, BoxWrite, ExecBackend, ExecError, ExecWrapper, ProcessControl, ProcessHandle, Signal,
};
use crate::git_guard::redirecting_env;
use async_trait::async_trait;
use rb_testing::TestDir;
use std::process::ExitStatus;
use std::sync::Mutex;

// ---- the parser ----

fn parse(output: &str) -> Porcelain {
    parse_porcelain_v2(output).expect("a branch.head line")
}

/// The counts of a set of files that differ one way each, apart from the files
/// that differ in both the index and the work tree: `both` of them.
fn changes(staged: u32, unstaged: u32, untracked: u32, conflicts: u32) -> GitChanges {
    changes_of(staged, unstaged, untracked, conflicts, 0)
}

fn changes_of(staged: u32, unstaged: u32, untracked: u32, conflicts: u32, both: u32) -> GitChanges {
    GitChanges {
        staged,
        unstaged,
        untracked,
        conflicts,
        paths: staged + unstaged + untracked + conflicts - both,
    }
}

fn branch(name: &str) -> GitHead {
    GitHead::Branch { name: name.into() }
}

#[test]
fn a_clean_branch_with_an_upstream() {
    let out = "# branch.oid 1bce1004f0a0a1a0f8ea4b02ffb0b5d0a94b2d6e\n\
               # branch.head main\n\
               # branch.upstream origin/main\n\
               # branch.ab +0 -0\n";
    assert_eq!(
        parse(out),
        Porcelain {
            head: branch("main"),
            upstream: Some(GitUpstream {
                name: "origin/main".into(),
                ahead: 0,
                behind: 0,
                gone: false
            }),
            changes: GitChanges::default(),
        }
    );
}

#[test]
fn ahead_and_behind_come_from_the_ab_header() {
    let out = "# branch.oid abc\n# branch.head feat/x\n# branch.upstream origin/feat/x\n\
               # branch.ab +12 -3\n";
    let upstream = parse(out).upstream.expect("an upstream");
    assert_eq!((upstream.ahead, upstream.behind), (12, 3));
    assert!(!upstream.gone);
}

#[test]
fn a_branch_with_no_upstream_has_none() {
    let out = "# branch.oid abc\n# branch.head topic\n";
    assert_eq!(parse(out).upstream, None);
}

#[test]
fn an_upstream_with_no_counts_is_gone() {
    let out = "# branch.oid abc\n# branch.head topic\n# branch.upstream origin/topic\n";
    assert_eq!(
        parse(out).upstream,
        Some(GitUpstream {
            name: "origin/topic".into(),
            ahead: 0,
            behind: 0,
            gone: true
        })
    );
}

#[test]
fn a_detached_head_shows_the_short_commit() {
    let out = "# branch.oid 1bce1004f0a0a1a0f8ea4b02ffb0b5d0a94b2d6e\n# branch.head (detached)\n";
    assert_eq!(
        parse(out).head,
        GitHead::Detached {
            commit: "1bce100".into()
        }
    );
}

#[test]
fn a_repository_with_no_commit_has_an_unborn_branch() {
    let out = "# branch.oid (initial)\n# branch.head main\n? notes.txt\n";
    let parsed = parse(out);
    assert_eq!(
        parsed.head,
        GitHead::Unborn {
            name: "main".into()
        }
    );
    assert_eq!(parsed.changes, changes(0, 0, 1, 0));
}

/// One row per kind of entry line, with the counts it adds.
#[test]
fn each_kind_of_change_is_counted() {
    let hash = "a".repeat(40);
    let cases = [
        // (line, staged, unstaged, untracked, conflicts)
        (
            format!("1 M. N... 100644 100644 100644 {hash} {hash} a.rs"),
            (1, 0, 0, 0),
        ),
        (
            format!("1 .M N... 100644 100644 100644 {hash} {hash} a.rs"),
            (0, 1, 0, 0),
        ),
        (
            format!("1 MM N... 100644 100644 100644 {hash} {hash} a.rs"),
            (1, 1, 0, 0),
        ),
        (
            format!("1 A. N... 000000 100644 100644 {hash} {hash} new.rs"),
            (1, 0, 0, 0),
        ),
        (
            format!("1 .D N... 100644 100644 000000 {hash} {hash} gone.rs"),
            (0, 1, 0, 0),
        ),
        (
            format!("1 D. N... 100644 000000 000000 {hash} {hash} gone.rs"),
            (1, 0, 0, 0),
        ),
        (
            format!("2 R. N... 100644 100644 100644 {hash} {hash} R100 new.rs\told.rs"),
            (1, 0, 0, 0),
        ),
        (
            format!("2 RM N... 100644 100644 100644 {hash} {hash} R90 new.rs\told.rs"),
            (1, 1, 0, 0),
        ),
        (
            format!("u UU N... 100644 100644 100644 100644 {hash} {hash} {hash} both.rs"),
            (0, 0, 0, 1),
        ),
        (
            format!("u AA N... 000000 100644 100644 100644 {hash} {hash} {hash} both.rs"),
            (0, 0, 0, 1),
        ),
        ("? new file with spaces.txt".to_string(), (0, 0, 1, 0)),
        // Ignored files are not changes.
        ("! target/".to_string(), (0, 0, 0, 0)),
    ];
    for (line, (staged, unstaged, untracked, conflicts)) in cases {
        let out = format!("# branch.oid abc\n# branch.head main\n{line}\n");
        // Each row is one file, so it is one path whatever it counts under.
        let one_path = GitChanges {
            staged,
            unstaged,
            untracked,
            conflicts,
            paths: u32::from(staged + unstaged + untracked + conflicts > 0),
        };
        assert_eq!(parse(&out).changes, one_path, "{line}");
    }
}

#[test]
fn changes_add_up_across_files() {
    let hash = "a".repeat(40);
    let out = format!(
        "# branch.oid abc\n# branch.head main\n\
         1 M. N... 100644 100644 100644 {hash} {hash} a\n\
         1 MM N... 100644 100644 100644 {hash} {hash} b\n\
         1 .M N... 100644 100644 100644 {hash} {hash} c\n\
         u UU N... 100644 100644 100644 100644 {hash} {hash} {hash} d\n\
         ? e\n? f\n! g\n"
    );
    let parsed = parse(&out);
    // `b` is in both the index and the work tree.
    assert_eq!(parsed.changes, changes_of(2, 2, 2, 1, 1));
    assert_eq!(parsed.changes.paths, 6);
    assert!(!parsed.changes.is_clean());
}

#[test]
fn unknown_lines_are_skipped_and_a_headless_output_is_refused() {
    let out = "# branch.oid abc\n# branch.head main\n# stash 2\n# branch.future x\nsurprise\n\n";
    assert_eq!(parse(out).changes, GitChanges::default());
    assert_eq!(parse_porcelain_v2(""), None);
    assert_eq!(parse_porcelain_v2("? only.txt\n"), None);
}

// ---- reading a real repository ----

/// What every git run of these tests sees: no user or system config, so the
/// machine's own settings (`status.showUntrackedFiles`, a global fsmonitor)
/// change nothing, and no search above the test's directory, so a temp
/// directory inside a checkout is not mistaken for part of it.
struct Hermetic {
    ceiling: PathBuf,
}

impl ExecWrapper for Hermetic {
    fn wrap(&self, mut spec: ProcessSpec) -> Result<ProcessSpec, ExecError> {
        spec.env.set("GIT_CONFIG_GLOBAL", "/dev/null");
        spec.env.set("GIT_CONFIG_NOSYSTEM", "1");
        spec.env.set("GIT_CEILING_DIRECTORIES", &self.ceiling);
        Ok(spec)
    }
}

fn hermetic(ceiling: &Path) -> Exec {
    Exec::local().with_wrapper(Arc::new(Hermetic {
        ceiling: ceiling.to_path_buf(),
    }))
}

/// Run `git args` in `dir` as a test author would, and fail on a non-zero
/// exit.
fn git(dir: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@t"])
        .args([
            "-c",
            "commit.gpgsign=false",
            "-c",
            "protocol.file.allow=always",
        ])
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CEILING_DIRECTORIES", dir.parent().unwrap_or(dir))
        .output()
        .expect("git runs");
    assert!(
        out.status.success(),
        "git {args:?} in {}: {}{}",
        dir.display(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn write(dir: &Path, name: &str, text: &str) {
    std::fs::write(dir.join(name), text).expect("write");
}

/// A repository on `main` with one commit holding `f.txt`.
fn repo(base: &TestDir, name: &str) -> PathBuf {
    let dir = base.join(name);
    std::fs::create_dir_all(&dir).expect("mkdir");
    git(&dir, &["init", "-q", "-b", "main"]);
    write(&dir, "f.txt", "one\n");
    git(&dir, &["add", "f.txt"]);
    git(&dir, &["commit", "-qm", "one"]);
    dir
}

async fn status_of(base: &TestDir, dir: &Path) -> GitStatus {
    match read(&hermetic(base), dir).await {
        Reading::Repo(status) => status,
        other => panic!("expected a repository, got {other:?}"),
    }
}

fn canonical(path: &Path) -> String {
    path.canonicalize()
        .expect("canonical")
        .display()
        .to_string()
}

#[tokio::test]
async fn starting_checkout_distinguishes_a_branch_from_detached_head() {
    let base = TestDir::new();
    let dir = repo(&base, "checkout");
    let exec = hermetic(&base);
    let on_branch = starting_checkout(&exec, &dir).await.unwrap();
    assert_eq!(on_branch.root, canonical(&dir));
    assert_eq!(on_branch.branch.as_deref(), Some("main"));
    assert!(on_branch.revision.len() >= 40);
    git(&dir, &["checkout", "--detach", "-q"]);
    let detached = starting_checkout(&exec, &dir).await.unwrap();
    assert_eq!(detached.revision, on_branch.revision);
    assert_eq!(detached.branch, None);
}

#[tokio::test]
async fn a_clean_repository() {
    let base = TestDir::new();
    let dir = repo(&base, "r");
    let status = status_of(&base, &dir).await;
    assert_eq!(status.root, canonical(&dir));
    assert_eq!(status.head, branch("main"));
    assert_eq!(status.upstream, None);
    assert!(status.changes.is_clean());
    assert_eq!(status.operation, None);
    assert!(!status.linked_worktree);
    assert!(!status.stale);
}

#[tokio::test]
async fn staged_unstaged_and_untracked_files_are_counted() {
    let base = TestDir::new();
    let dir = repo(&base, "r");
    write(&dir, "g.txt", "g\n");
    git(&dir, &["add", "g.txt"]);
    write(&dir, "f.txt", "one\ntwo\n");
    write(&dir, "u1.txt", "u\n");
    write(&dir, "u2.txt", "u\n");
    let status = status_of(&base, &dir).await;
    assert_eq!(status.changes, changes(1, 1, 2, 0));
}

#[tokio::test]
async fn a_subdirectory_reads_the_same_repository() {
    let base = TestDir::new();
    let dir = repo(&base, "r");
    std::fs::create_dir(dir.join("sub")).expect("mkdir");
    let status = status_of(&base, &dir.join("sub")).await;
    assert_eq!(status.root, canonical(&dir));
    assert!(!status.linked_worktree, "a subdirectory is not a worktree");
}

#[tokio::test]
async fn a_detached_head() {
    let base = TestDir::new();
    let dir = repo(&base, "r");
    git(&dir, &["checkout", "-q", "--detach"]);
    let status = status_of(&base, &dir).await;
    let GitHead::Detached { commit } = status.head else {
        panic!("expected a detached head, got {:?}", status.head);
    };
    assert_eq!(commit.len(), SHORT_COMMIT);
}

#[tokio::test]
async fn a_repository_with_no_commit() {
    let base = TestDir::new();
    let dir = base.join("r");
    std::fs::create_dir(&dir).expect("mkdir");
    git(&dir, &["init", "-q", "-b", "trunk"]);
    write(&dir, "a.txt", "a\n");
    let status = status_of(&base, &dir).await;
    assert_eq!(
        status.head,
        GitHead::Unborn {
            name: "trunk".into()
        }
    );
    assert_eq!(status.changes, changes(0, 0, 1, 0));
}

#[tokio::test]
async fn ahead_and_behind_the_upstream() {
    let base = TestDir::new();
    let remote = base.join("remote.git");
    std::fs::create_dir(&remote).expect("mkdir");
    git(&remote, &["init", "-q", "--bare", "-b", "main"]);
    let a = repo(&base, "a");
    git(&a, &["remote", "add", "origin", remote.to_str().unwrap()]);
    git(&a, &["push", "-q", "-u", "origin", "main"]);
    // Another clone adds a commit to the remote: `a` falls behind by one.
    git(&base, &["clone", "-q", remote.to_str().unwrap(), "b"]);
    let b = base.join("b");
    write(&b, "b.txt", "b\n");
    git(&b, &["add", "b.txt"]);
    git(&b, &["commit", "-qm", "b"]);
    git(&b, &["push", "-q"]);
    git(&a, &["fetch", "-q"]);
    // And `a` makes two of its own.
    for n in ["x", "y"] {
        write(&a, &format!("{n}.txt"), n);
        git(&a, &["add", "."]);
        git(&a, &["commit", "-qm", n]);
    }
    let upstream = status_of(&base, &a).await.upstream.expect("an upstream");
    assert_eq!(
        upstream,
        GitUpstream {
            name: "origin/main".into(),
            ahead: 2,
            behind: 1,
            gone: false
        }
    );
}

/// Two branches that change one line differently.
fn diverged(base: &TestDir) -> PathBuf {
    let dir = repo(base, "r");
    git(&dir, &["checkout", "-q", "-b", "other"]);
    write(&dir, "f.txt", "other\n");
    git(&dir, &["commit", "-qam", "other"]);
    git(&dir, &["checkout", "-q", "main"]);
    write(&dir, "f.txt", "main\n");
    git(&dir, &["commit", "-qam", "main"]);
    dir
}

/// A command that stops on a conflict exits non-zero, which is the point.
fn git_conflicts(dir: &Path, args: &[&str]) {
    let out = std::process::Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@t"])
        .args(["-c", "commit.gpgsign=false", "-c", "core.editor=true"])
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .expect("git runs");
    assert!(!out.status.success(), "git {args:?} was meant to conflict");
}

/// One row per operation: how to start it, and what the repository then says.
#[tokio::test]
async fn an_operation_that_stopped_on_a_conflict() {
    let cases: [(&[&str], GitOperation); 4] = [
        (&["merge", "other"], GitOperation::Merge),
        (&["rebase", "other"], GitOperation::Rebase),
        (&["cherry-pick", "other"], GitOperation::CherryPick),
        (&["revert", "HEAD~1"], GitOperation::Revert),
    ];
    for (args, operation) in cases {
        let base = TestDir::new();
        let dir = diverged(&base);
        git_conflicts(&dir, args);
        let status = status_of(&base, &dir).await;
        assert_eq!(status.operation, Some(operation), "{args:?}");
        assert_eq!(status.changes.conflicts, 1, "{args:?}");
    }
}

#[tokio::test]
async fn a_bisect_is_told() {
    let base = TestDir::new();
    let dir = repo(&base, "r");
    write(&dir, "f.txt", "two\n");
    git(&dir, &["commit", "-qam", "two"]);
    git(&dir, &["bisect", "start", "HEAD", "HEAD~1"]);
    assert_eq!(
        status_of(&base, &dir).await.operation,
        Some(GitOperation::Bisect)
    );
}

/// `git am` keeps its state in the directory a rebase does, and a marker file
/// inside it says which of them runs.
#[tokio::test]
async fn an_am_that_stopped_on_a_conflict() {
    let base = TestDir::new();
    let dir = diverged(&base);
    let patch = git(&dir, &["format-patch", "-1", "other", "--stdout"]);
    write(&base, "other.patch", &patch);
    git_conflicts(&dir, &["am", base.join("other.patch").to_str().unwrap()]);
    assert_eq!(
        status_of(&base, &dir).await.operation,
        Some(GitOperation::Am)
    );
}

#[tokio::test]
async fn a_linked_worktree_says_so() {
    let base = TestDir::new();
    let dir = repo(&base, "r");
    let linked = base.join("wt");
    git(
        &dir,
        &[
            "worktree",
            "add",
            "-q",
            linked.to_str().unwrap(),
            "-b",
            "wt",
        ],
    );
    let status = status_of(&base, &linked).await;
    assert!(status.linked_worktree);
    assert_eq!(status.head, branch("wt"));
    assert_eq!(status.root, canonical(&linked));
    assert!(!status_of(&base, &dir).await.linked_worktree);
}

#[tokio::test]
async fn a_directory_outside_a_repository_has_no_status() {
    let base = TestDir::new();
    let dir = base.join("plain");
    std::fs::create_dir(&dir).expect("mkdir");
    assert_eq!(read(&hermetic(&base), &dir).await, Reading::NotRepo);
}

#[tokio::test]
async fn a_bare_repository_has_no_work_tree_to_report() {
    let base = TestDir::new();
    let dir = base.join("bare.git");
    std::fs::create_dir(&dir).expect("mkdir");
    git(&dir, &["init", "-q", "--bare"]);
    assert_eq!(read(&hermetic(&base), &dir).await, Reading::NotRepo);
}

/// The repository's own config names a program for `git status` to start. The
/// read starts none.
#[tokio::test]
async fn the_read_runs_none_of_the_repositorys_programs() {
    let base = TestDir::new();
    let dir = repo(&base, "r");
    let ran = base.join("ran");
    let hook = base.join("hook.sh");
    write(
        &base,
        "hook.sh",
        &format!("#!/bin/sh\necho \"$1\" >> {}\nexit 1\n", ran.display()),
    );
    std::fs::set_permissions(&hook, std::os::unix::fs::PermissionsExt::from_mode(0o755))
        .expect("chmod");
    git(
        &dir,
        &["config", "core.fsmonitor", &hook.display().to_string()],
    );
    write(&dir, "f.txt", "changed\n");

    // The control: plain `git status` runs it, so the test can see what it
    // guards against.
    let spec = git_spec(&dir, ["status", "--porcelain"]);
    hermetic(&base).capture(spec, None).await.expect("runs");
    assert!(ran.exists(), "the hostile config ran nothing unguarded");
    std::fs::remove_file(&ran).expect("rm");

    let status = status_of(&base, &dir).await;
    assert!(!status.changes.is_clean());
    assert!(
        !ran.exists(),
        "the read ran: {}",
        std::fs::read_to_string(&ran).unwrap_or_default()
    );
}

// ---- git that answers badly ----

/// A process that has written `stdout` and exited with `code`.
struct Canned {
    stdout: Option<Vec<u8>>,
    code: i32,
}

struct NoControl;

impl ProcessControl for NoControl {
    fn signal(&self, _signal: Signal) {}

    fn group_alive(&self) -> bool {
        false
    }
}

#[async_trait]
impl ProcessHandle for Canned {
    fn pid(&self) -> Option<u32> {
        None
    }

    fn control(&self) -> Arc<dyn ProcessControl> {
        Arc::new(NoControl)
    }

    fn take_stdin(&mut self) -> Option<BoxWrite> {
        None
    }

    fn take_stdout(&mut self) -> Option<BoxRead> {
        self.stdout
            .take()
            .map(|bytes| Box::new(std::io::Cursor::new(bytes)) as BoxRead)
    }

    fn take_stderr(&mut self) -> Option<BoxRead> {
        None
    }

    async fn wait(&mut self) -> std::io::Result<ExitStatus> {
        Ok(std::os::unix::process::ExitStatusExt::from_raw(
            (self.code & 0xff) << 8,
        ))
    }

    fn try_wait(&mut self) -> std::io::Result<Option<ExitStatus>> {
        Ok(None)
    }
}

/// Answers `git rev-parse` and `git status` from a script, and records what
/// it was asked. Each `rev-parse` takes the next answer of its list, and the
/// last one stands from then on.
struct Script {
    rev_parse: Mutex<std::collections::VecDeque<(i32, String)>>,
    last_rev_parse: Mutex<(i32, String)>,
    status: (i32, String),
    asked: Mutex<Vec<String>>,
}

impl Script {
    fn answering(rev_parse: (i32, &str), status: (i32, &str)) -> Arc<Self> {
        Self::answering_in_turn(&[rev_parse], status)
    }

    fn answering_in_turn(rev_parse: &[(i32, &str)], status: (i32, &str)) -> Arc<Self> {
        Arc::new(Self {
            rev_parse: Mutex::new(
                rev_parse
                    .iter()
                    .map(|(code, out)| (*code, out.to_string()))
                    .collect(),
            ),
            last_rev_parse: Mutex::new((0, String::new())),
            status: (status.0, status.1.to_string()),
            asked: Mutex::new(Vec::new()),
        })
    }

    fn exec(self: &Arc<Self>) -> Exec {
        Exec::with_backend(self.clone())
    }
}

#[async_trait]
impl ExecBackend for Script {
    async fn spawn(&self, spec: ProcessSpec) -> Result<Box<dyn ProcessHandle>, ExecError> {
        let args: Vec<String> = spec
            .args
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        self.asked.lock().unwrap().push(args.join(" "));
        let (code, out) = if args.iter().any(|arg| arg == "rev-parse") {
            let mut last = self.last_rev_parse.lock().unwrap();
            if let Some(next) = self.rev_parse.lock().unwrap().pop_front() {
                *last = next;
            }
            last.clone()
        } else {
            self.status.clone()
        };
        Ok(Box::new(Canned {
            stdout: Some(out.into_bytes()),
            code,
        }))
    }
}

const LAYOUT: &str = "/work/repo\n.git\n.git\n";
const HEADS: &str = "# branch.oid abc\n# branch.head main\n";

#[tokio::test]
async fn the_read_asks_for_two_runs_and_takes_no_optional_lock() {
    let dir = TestDir::new();
    let script = Script::answering((0, LAYOUT), (0, HEADS));
    let reading = read(&script.exec(), &dir).await;
    let Reading::Repo(status) = reading else {
        panic!("expected a repository, got {reading:?}");
    };
    assert_eq!(status.root, "/work/repo");
    assert_eq!(
        *script.asked.lock().unwrap(),
        [
            "rev-parse --show-toplevel --git-dir --git-common-dir",
            "--no-optional-locks status --porcelain=v2 --branch",
        ]
    );
}

#[tokio::test]
async fn a_failure_of_git_is_unknown_and_of_the_repository_is_not_one() {
    /// The answers `rev-parse` gives in turn, the one `status` gives, and what
    /// the read makes of them.
    type Case<'a> = (&'a [(i32, &'a str)], (i32, &'a str), Reading);
    let cases: [Case; 5] = [
        // rev-parse outside a repository.
        (&[(128, "")], (0, HEADS), Reading::NotRepo),
        // `git status` fails in a repository `rev-parse` found twice: a
        // required clean filter, a corrupt index. The last state stands.
        (&[(0, LAYOUT)], (128, ""), Reading::Unknown),
        // The repository went away between the two runs.
        (&[(0, LAYOUT), (128, "")], (128, ""), Reading::NotRepo),
        // Output this cannot read.
        (&[(0, "/work/repo\n")], (0, HEADS), Reading::Unknown),
        (&[(0, LAYOUT)], (0, "# branch.oid abc\n"), Reading::Unknown),
    ];
    for (rev_parse, status, expected) in cases {
        let dir = TestDir::new();
        let script = Script::answering_in_turn(rev_parse, status);
        assert_eq!(
            read(&script.exec(), &dir).await,
            expected,
            "{rev_parse:?} {status:?}"
        );
    }
}

/// A required clean filter, as git-crypt and git-lfs set one, fails `git
/// status` for a file that is stat-dirty once the guard blanks the filter.
/// That is a failure of git, not the end of the repository.
#[tokio::test]
async fn a_failing_clean_filter_leaves_the_state_unknown_not_gone() {
    let base = TestDir::new();
    let dir = repo(&base, "r");
    git(&dir, &["config", "filter.crypt.clean", "false"]);
    git(&dir, &["config", "filter.crypt.required", "true"]);
    write(&dir, ".gitattributes", "f.txt filter=crypt\n");
    // The same bytes with a new stat: git must run the filter to know they
    // are the same.
    write(&dir, "f.txt", "one\n");
    let reading = read(&hermetic(&base), &dir).await;
    assert_eq!(reading, Reading::Unknown);
}

/// The daemon's environment cannot redirect the read, or hand it config.
#[test]
fn the_environment_that_redirects_git_is_scrubbed_from_the_read() {
    let names = redirecting_env(
        [
            "PATH",
            "GIT_CONFIG_COUNT",
            "GIT_CONFIG_KEY_3",
            "GIT_CONFIG_VALUE_3",
            "GIT_CONFIG_PARAMETERS",
            "GIT_CONFIG_GLOBAL",
            "HOME",
            "GIT_PAGER",
        ]
        .map(std::ffi::OsString::from),
    );
    for must in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_COMMON_DIR",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_NAMESPACE",
        "GIT_CONFIG_COUNT",
        "GIT_CONFIG_KEY_3",
        "GIT_CONFIG_VALUE_3",
        "GIT_CONFIG_PARAMETERS",
        "GIT_CONFIG_GLOBAL",
    ] {
        assert!(names.iter().any(|name| name == must), "{must} stays");
    }
    for stays in ["PATH", "HOME", "GIT_PAGER"] {
        assert!(!names.iter().any(|name| name == stays), "{stays} goes");
    }
}

/// Both runs of a read take the names out of the process's environment, and
/// the guard then counts its overrides from none, not from the daemon's.
#[test]
fn a_read_asks_the_backend_to_take_the_redirecting_names_out() {
    let spec = git_spec(Path::new("/work"), ["status"]);
    for name in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_NAMESPACE",
    ] {
        assert!(spec.env.remove.iter().any(|n| n == name), "{name}");
    }
}

#[tokio::test]
async fn git_that_is_not_installed_is_unknown() {
    struct Missing;

    #[async_trait]
    impl ExecBackend for Missing {
        async fn spawn(&self, _spec: ProcessSpec) -> Result<Box<dyn ProcessHandle>, ExecError> {
            Err(ExecError::Process("no such program: git".into()))
        }
    }

    let dir = TestDir::new();
    assert_eq!(
        read(&Exec::with_backend(Arc::new(Missing)), &dir).await,
        Reading::Unknown
    );
}

/// A git that never answers is cut off at its timeout, on the virtual clock,
/// and the read gives up instead of waiting.
#[tokio::test(start_paused = true)]
async fn a_git_that_never_answers_is_unknown() {
    struct Silent {
        held: Mutex<Vec<tokio::io::DuplexStream>>,
    }

    struct Hung {
        stdout: Option<tokio::io::DuplexStream>,
        ended: tokio::sync::watch::Receiver<bool>,
        control: Arc<Kill>,
    }

    struct Kill(tokio::sync::watch::Sender<bool>);

    impl ProcessControl for Kill {
        fn signal(&self, signal: Signal) {
            if signal == Signal::Kill {
                self.0.send_replace(true);
            }
        }

        fn group_alive(&self) -> bool {
            false
        }
    }

    #[async_trait]
    impl ProcessHandle for Hung {
        fn pid(&self) -> Option<u32> {
            None
        }

        fn control(&self) -> Arc<dyn ProcessControl> {
            self.control.clone()
        }

        fn take_stdin(&mut self) -> Option<BoxWrite> {
            None
        }

        fn take_stdout(&mut self) -> Option<BoxRead> {
            self.stdout.take().map(|pipe| Box::new(pipe) as BoxRead)
        }

        fn take_stderr(&mut self) -> Option<BoxRead> {
            None
        }

        async fn wait(&mut self) -> std::io::Result<ExitStatus> {
            let _ = self.ended.wait_for(|ended| *ended).await;
            Ok(std::os::unix::process::ExitStatusExt::from_raw(9))
        }

        fn try_wait(&mut self) -> std::io::Result<Option<ExitStatus>> {
            Ok(None)
        }
    }

    #[async_trait]
    impl ExecBackend for Silent {
        async fn spawn(&self, _spec: ProcessSpec) -> Result<Box<dyn ProcessHandle>, ExecError> {
            let (writer, reader) = tokio::io::duplex(64);
            // The writer stays open, so the pipe never reaches its end.
            self.held.lock().unwrap().push(writer);
            let (end, ended) = tokio::sync::watch::channel(false);
            Ok(Box::new(Hung {
                stdout: Some(reader),
                ended,
                control: Arc::new(Kill(end)),
            }))
        }
    }

    let dir = TestDir::new();
    let exec = Exec::with_backend(Arc::new(Silent {
        held: Mutex::new(Vec::new()),
    }));
    assert_eq!(read(&exec, &dir).await, Reading::Unknown);
}
