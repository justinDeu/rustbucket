//! A real server process: the test server binary of this crate.

use crate::support::eventually;
use rb_mcp::config::ServerSpec;
use rb_mcp::{McpEvent, McpOptions, McpSession, SessionContext, StartAs};
use rb_schema::ipc::McpServerState;
use rb_tools::exec::{Exec, ExecError, ExecPurpose, ExecWrapper, ProcessSpec};
use serde_json::json;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const SERVER: &str = env!("CARGO_BIN_EXE_rb-mcp-test-server");

struct Process {
    session: McpSession,
    work: tempfile::TempDir,
    _events: Arc<Mutex<Vec<McpEvent>>>,
}

async fn start(options: McpOptions) -> Process {
    let work = tempfile::tempdir().unwrap();
    let events = Arc::new(Mutex::new(Vec::new()));
    let sink = events.clone();
    let session = McpSession::new(
        SessionContext {
            session_id: "s-proc".into(),
            project_dir: work.path().to_path_buf(),
            roots: vec![work.path().to_path_buf()],
            media_dir: work.path().join("media"),
        },
        options,
        Arc::new(move |event| sink.lock().unwrap().push(event)),
        vec![(ServerSpec::stdio("proc", SERVER, vec![]), StartAs::Start)],
    );
    session.start();
    session.settle(Duration::from_secs(10)).await;
    Process {
        session,
        work,
        _events: events,
    }
}

impl Process {
    async fn call(&self, name: &str, args: serde_json::Value) -> rb_tools::ToolOutput {
        let tool = self
            .session
            .tools()
            .into_iter()
            .find(|t| t.descriptor().name == name)
            .unwrap_or_else(|| panic!("no tool {name}"));
        tool.run(args, &rb_tools::ToolContext::new(self.work.path()))
            .await
    }

    fn info(&self) -> rb_schema::ipc::McpServerInfo {
        self.session.status().remove(0)
    }
}

fn alive(pid: i32) -> bool {
    // A zombie still answers kill(0); read its state.
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => !stat
            .rsplit(')')
            .next()
            .is_some_and(|rest| rest.trim_start().starts_with('Z')),
        Err(_) => false,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stdio_server_starts_answers_and_its_stderr_is_kept() {
    let p = start(McpOptions::default()).await;
    let info = p.info();
    assert_eq!(info.state, McpServerState::Ready, "{info:?}");
    assert_eq!(info.protocol_version.as_deref(), Some("2025-11-25"));
    assert_eq!(
        p.call("mcp__proc__echo", json!({"text": "hi"})).await.text,
        "echo: hi"
    );
    assert!(
        eventually(|| p
            .info()
            .stderr_tail
            .is_some_and(|tail| tail.contains("test server starting")))
        .await,
        "{:?}",
        p.info().stderr_tail
    );
    let env = p
        .call("mcp__proc__env", json!({"name": "RUSTBUCKET_PROJECT_DIR"}))
        .await;
    let dir = p.work.path().display().to_string();
    assert_eq!(env.text, format!("RUSTBUCKET_PROJECT_DIR={dir} cwd={dir}"));
    p.session.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn closing_kills_the_whole_process_group() {
    let p = start(McpOptions::default()).await;
    let pidfile = p.work.path().join("child.pid");
    let out = p
        .call(
            "mcp__proc__spawn_child",
            json!({"pidfile": pidfile.display().to_string()}),
        )
        .await;
    assert_eq!(out.text, "spawned", "{out:?}");
    let grandchild: i32 = std::fs::read_to_string(&pidfile).unwrap().parse().unwrap();
    assert!(alive(grandchild));
    p.session.close().await;
    assert!(
        eventually(|| !alive(grandchild)).await,
        "the grandchild {grandchild} outlived its server"
    );
    assert_eq!(p.info().state, McpServerState::Disabled);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_server_that_exits_mid_call_fails_with_its_status_and_stderr() {
    let p = start(McpOptions::default()).await;
    let out = p.call("mcp__proc__exit", json!({"code": "7"})).await;
    assert!(out.is_error);
    assert!(out.text.contains("stopped during the call"), "{}", out.text);
    assert!(out.text.contains("fatal: asked to exit"), "{}", out.text);
    assert!(eventually(|| p.info().state == McpServerState::Failed).await);
    let error = p.info().error.unwrap();
    assert!(error.contains("exit status: 7"), "{error}");
    // The next call starts it again.
    assert_eq!(
        p.call("mcp__proc__echo", json!({"text": "x"})).await.text,
        "echo: x"
    );
    p.session.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_server_that_cannot_start_says_why() {
    let work = tempfile::tempdir().unwrap();
    let session = McpSession::new(
        SessionContext {
            session_id: "s".into(),
            project_dir: work.path().to_path_buf(),
            roots: vec![],
            media_dir: work.path().to_path_buf(),
        },
        McpOptions::default(),
        Arc::new(|_| {}),
        vec![(
            ServerSpec::stdio("gone", "/nonexistent/mcp-server", vec![]),
            StartAs::Start,
        )],
    );
    session.start();
    session.settle(Duration::from_secs(5)).await;
    let info = session.status().remove(0);
    assert_eq!(info.state, McpServerState::Failed);
    assert!(
        info.error
            .as_deref()
            .unwrap()
            .contains("could not start /nonexistent/mcp-server"),
        "{info:?}"
    );
    assert!(session.tools().is_empty());
}

/// Adds a variable, as a sandbox launcher would add its own.
struct Mark;

impl ExecWrapper for Mark {
    fn wrap(&self, mut spec: ProcessSpec) -> Result<ProcessSpec, ExecError> {
        assert_eq!(spec.purpose, ExecPurpose::McpServer);
        spec.env.set("WRAPPED", "yes");
        Ok(spec)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_exec_wrapper_sees_every_stdio_server() {
    let p = start(McpOptions {
        exec: Exec::local().with_wrapper(Arc::new(Mark)),
        ..McpOptions::default()
    })
    .await;
    let out = p.call("mcp__proc__env", json!({"name": "WRAPPED"})).await;
    assert!(out.text.starts_with("WRAPPED=yes"), "{}", out.text);
    p.session.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_server_that_never_lists_its_tools_is_stopped_at_the_startup_limit() {
    let work = tempfile::tempdir().unwrap();
    let pidfile = work.path().join("server.pid");
    let mut spec = ServerSpec::stdio("hang", SERVER, vec![]);
    if let rb_mcp::config::TransportSpec::Stdio { env, .. } = &mut spec.transport {
        env.insert("RB_TEST_SERVER_HANG_LIST".into(), "1".into());
        env.insert(
            "RB_TEST_SERVER_PIDFILE".into(),
            pidfile.display().to_string(),
        );
    }
    spec.startup_timeout_ms = Some(800);
    let session = McpSession::new(
        SessionContext {
            session_id: "s".into(),
            project_dir: work.path().to_path_buf(),
            roots: vec![],
            media_dir: work.path().to_path_buf(),
        },
        McpOptions::default(),
        Arc::new(|_| {}),
        vec![(spec, StartAs::Start)],
    );
    session.start();
    session.settle(Duration::from_secs(5)).await;
    let info = session.status().remove(0);
    assert_eq!(info.state, McpServerState::Failed, "{info:?}");
    assert!(
        info.error
            .as_deref()
            .unwrap()
            .contains("did not list its tools within"),
        "{info:?}"
    );
    let pid: i32 = std::fs::read_to_string(&pidfile)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(
        eventually(|| !alive(pid)).await,
        "the server {pid} was left running"
    );
}
