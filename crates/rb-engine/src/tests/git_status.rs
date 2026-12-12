//! A session's git state: read when it opens, sent to its clients as a status
//! change, read again when a tool finishes or a client asks, and gone with the
//! session. The repository is a real one, read by real git.

use super::*;
use crate::testing::{FnProvider, build_engine_with_exec, fake_config_in, text};
use rb_schema::status::{GitHead, GitStatus};
use rb_tools::exec::{Exec, ExecError, ExecWrapper, ProcessSpec};

/// The machine's own git settings change nothing: no user or system config.
struct Hermetic;

impl ExecWrapper for Hermetic {
    fn wrap(&self, mut spec: ProcessSpec) -> Result<ProcessSpec, ExecError> {
        spec.env.set("GIT_CONFIG_GLOBAL", "/dev/null");
        spec.env.set("GIT_CONFIG_NOSYSTEM", "1");
        Ok(spec)
    }
}

fn git(dir: &std::path::Path, args: &[&str]) {
    let out = std::process::Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@t"])
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .expect("git runs");
    assert!(out.status.success(), "git {args:?}: {out:?}");
}

type Inbox = tokio::sync::mpsc::UnboundedReceiver<Arc<rb_ipc::ServerMessage>>;

/// The next status the client is sent, whatever it says of git.
async fn next_status(inbox: &mut Inbox) -> rb_schema::status::StatusSnapshot {
    tokio::time::timeout(rb_testing::HANG_LIMIT, async {
        loop {
            let message = inbox.recv().await.expect("the session stays open");
            for event in message.to_server_events() {
                if let ServerEvent::StatusChanged { status } = event {
                    return status;
                }
            }
        }
    })
    .await
    .expect("a status came")
}

/// The first status of the session's with a repository `wanted` accepts. The
/// state the session holds counts as the first, since the read may have
/// finished before the client attached, and the ones the client is sent
/// follow it.
async fn until(fx: &Fixture, inbox: &mut Inbox, wanted: impl Fn(&GitStatus) -> bool) -> GitStatus {
    if let Some(git) = fx.app.status_snapshot(&fx.id).await.and_then(|s| s.git)
        && wanted(&git)
    {
        return git;
    }
    loop {
        if let Some(git) = next_status(inbox).await.git
            && wanted(&git)
        {
            return git;
        }
    }
}

struct Fixture {
    app: Arc<Engine>,
    id: String,
    project: std::path::PathBuf,
    /// Last: it holds the directories the engine writes into.
    _tmp: tempfile::TempDir,
}

impl Fixture {
    async fn new() -> Self {
        let tmp = tempfile::tempdir().expect("tempdir");
        let config = fake_config_in(tmp.path(), &["anthropic"]);
        let project = tmp.path().join("project");
        std::fs::create_dir_all(&project).expect("project");
        git(&project, &["init", "-q", "-b", "main"]);
        std::fs::write(project.join("f.txt"), "one\n").expect("write");
        git(&project, &["add", "f.txt"]);
        git(&project, &["commit", "-qm", "one"]);
        let project = std::fs::canonicalize(project).expect("canonical");
        let exec = Exec::local().with_wrapper(Arc::new(Hermetic));
        let app = Arc::new(build_engine_with_exec(config, exec).expect("build_engine"));
        let (provider, _) = FnProvider::new(|_, _| text("ok"));
        app.set_provider_for_test(provider).await;
        let (provider, model) = app.default_selection().await;
        let id = app
            .open_session(None, provider, model, project.to_string_lossy().to_string())
            .await
            .expect("open_session")
            .into_iter()
            .find_map(|event| match event {
                ServerEvent::SessionOpened { session_id, .. } => Some(session_id),
                _ => None,
            })
            .expect("SessionOpened");
        Self {
            app,
            id,
            project,
            _tmp: tmp,
        }
    }

    /// A client as the TUI is, which stays while the receiver lives.
    async fn attach(&self) -> Inbox {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        self.app
            .attach_writer_as(&self.id, tx, rb_ipc::ClientKind::Tui)
            .await
            .expect("attach");
        rx
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_is_told_the_repository_the_session_runs_in() {
    let fx = Fixture::new().await;
    let mut client = fx.attach().await;
    let git = until(&fx, &mut client, |_| true).await;
    assert_eq!(git.root, fx.project.to_string_lossy());
    assert_eq!(
        git.head,
        GitHead::Branch {
            name: "main".into()
        }
    );
    assert!(git.changes.is_clean());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_that_asks_gets_the_change_made_outside_the_agent() {
    let fx = Fixture::new().await;
    let mut client = fx.attach().await;
    assert!(until(&fx, &mut client, |_| true).await.changes.is_clean());
    std::fs::write(fx.project.join("new.txt"), "x\n").expect("write");
    fx.app.refresh_git_status(&fx.id);
    let git = until(&fx, &mut client, |git| git.changes.untracked == 1).await;
    assert_eq!(git.changes.untracked, 1);
}

/// A tool that finished may have changed files, and its result is the cue to
/// read: no client asks.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tool_result_reads_the_repository_again() {
    let fx = Fixture::new().await;
    let mut client = fx.attach().await;
    assert!(until(&fx, &mut client, |_| true).await.changes.is_clean());
    std::fs::write(fx.project.join("f.txt"), "two\n").expect("write");
    fx.app
        .get_bus(&fx.id)
        .await
        .expect("bus")
        .send(ServerEvent::ToolExecuted {
            tool: "shell".into(),
            args: serde_json::json!({}),
            result: String::new(),
        });
    let git = until(&fx, &mut client, |git| git.changes.unstaged == 1).await;
    assert_eq!(git.changes.unstaged, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_status_snapshot_a_new_client_is_sent_carries_the_state() {
    let fx = Fixture::new().await;
    let mut first = fx.attach().await;
    until(&fx, &mut first, |_| true).await;
    let status = fx.app.status_snapshot(&fx.id).await.expect("a status");
    assert_eq!(status.git.expect("read").head.branch(), Some("main"));
}
