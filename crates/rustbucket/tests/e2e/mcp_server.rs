//! A session's tools served over MCP through the real binary: an rmcp client
//! launches `rustbucket mcp serve` and calls tools, under the session's permission
//! policy, with an approval answered by a client attached to the session.

use crate::harness::{Env, Holder, Script};
use rmcp::model::{
    CallToolRequestParams, CallToolResult, ProgressNotificationParam, ProtocolVersion,
};
use rmcp::service::{NotificationContext, RoleClient, RunningService};
use rmcp::{ClientHandler, ClientLifecycleMode, ClientServiceExt};
use serde_json::{Value, json};
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Child;
use tokio::sync::mpsc;

struct Client {
    progress: mpsc::UnboundedSender<String>,
    listed: mpsc::UnboundedSender<()>,
}

impl ClientHandler for Client {
    async fn on_progress(
        &self,
        params: ProgressNotificationParam,
        _context: NotificationContext<RoleClient>,
    ) {
        let _ = self.progress.send(params.message.unwrap_or_default());
    }

    async fn on_tool_list_changed(&self, _context: NotificationContext<RoleClient>) {
        let _ = self.listed.send(());
    }
}

/// An MCP client on a running `rustbucket mcp serve`.
struct Mcp {
    client: RunningService<RoleClient, Client>,
    progress: mpsc::UnboundedReceiver<String>,
    /// One for each `tools/list_changed` notification the connection got.
    listed: mpsc::UnboundedReceiver<()>,
    child: Child,
}

#[derive(Clone, Copy)]
enum Era {
    Legacy,
    Modern,
}

impl Mcp {
    async fn start(env: &Env, args: &[&str], era: Era) -> Self {
        let mut command = env.command(args);
        command.stdin(Stdio::piped());
        let mut child = command.spawn().expect("spawn rustbucket mcp serve");
        let stdin = child.stdin.take().expect("stdin");
        let stdout = child.stdout.take().expect("stdout");
        let (tx, progress) = mpsc::unbounded_channel();
        let (listed_tx, listed) = mpsc::unbounded_channel();
        let lifecycle = match era {
            Era::Legacy => ClientLifecycleMode::Initialize,
            Era::Modern => ClientLifecycleMode::Discover {
                preferred_versions: vec![ProtocolVersion::V_2026_07_28],
            },
        };
        let client = tokio::time::timeout(
            Duration::from_secs(60),
            Client {
                progress: tx,
                listed: listed_tx,
            }
            .serve_with_lifecycle((stdout, stdin), lifecycle),
        )
        .await
        .expect("the server answers the handshake")
        .expect("the handshake");
        Self {
            client,
            progress,
            listed,
            child,
        }
    }

    async fn call(&self, name: &str, arguments: Value) -> CallToolResult {
        let mut params = CallToolRequestParams::new(name.to_string());
        if let Value::Object(map) = arguments {
            params = params.with_arguments(map);
        }
        self.client.call_tool(params).await.expect("a call result")
    }

    /// Close the client and wait for the process to exit.
    async fn finish(self) -> std::process::ExitStatus {
        self.finish_with_stderr().await.0
    }

    /// [`Mcp::finish`], with what the process wrote to stderr.
    async fn finish_with_stderr(self) -> (std::process::ExitStatus, String) {
        use tokio::io::AsyncReadExt;
        let Self {
            client, mut child, ..
        } = self;
        drop(client);
        let status = tokio::time::timeout(Duration::from_secs(30), child.wait())
            .await
            .expect("rustbucket mcp serve exits when its client goes")
            .expect("wait");
        let mut stderr = String::new();
        if let Some(mut pipe) = child.stderr.take() {
            let _ = pipe.read_to_string(&mut stderr).await;
        }
        (status, stderr)
    }
}

fn text_of(result: &CallToolResult) -> String {
    let content = serde_json::to_value(&result.content).unwrap();
    content[0]["text"].as_str().unwrap_or_default().to_string()
}

fn is_error(result: &CallToolResult) -> bool {
    result.is_error == Some(true)
}

macro_rules! both_eras {
    ($($scenario:ident),* $(,)?) => {$(
        mod $scenario {
            #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
            async fn legacy() {
                super::$scenario(super::Era::Legacy).await
            }

            #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
            async fn modern() {
                super::$scenario(super::Era::Modern).await
            }
        }
    )*};
}

both_eras!(
    an_mcp_client_lists_the_tools_and_reads_a_file_in_a_live_session,
    a_reload_tells_the_client_that_the_tools_may_have_changed,
);

async fn an_mcp_client_lists_the_tools_and_reads_a_file_in_a_live_session(era: Era) {
    let env = Env::new(Script::new()).await;
    env.write_file("note.txt", "hello\nworld\n");
    let _daemon = env.serve().await;
    let (_holder, id) = Holder::open(&env, None).await;
    let mcp = Mcp::start(&env, &["mcp", "serve", "--session", &id], era).await;

    let tools = mcp.client.peer().list_all_tools().await.expect("tools");
    let names: Vec<String> = tools.iter().map(|t| t.name.to_string()).collect();
    for expected in [
        "read_file",
        "edit_file",
        "write_file",
        "shell",
        "grep",
        "glob",
    ] {
        assert!(
            names.iter().any(|n| n == expected),
            "{expected} in {names:?}"
        );
    }
    assert!(!names.iter().any(|n| n == "exit_plan"), "{names:?}");

    let result = mcp.call("read_file", json!({"path": "note.txt"})).await;
    assert!(!is_error(&result), "{result:?}");
    assert_eq!(text_of(&result), "1\thello\n2\tworld");
    assert!(mcp.finish().await.success());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_shell_call_asks_and_an_approval_from_an_attached_client_completes_it() {
    let env = Env::new(Script::new()).await;
    let _daemon = env.serve().await;
    let (mut holder, id) = Holder::open(&env, None).await;
    let mut mcp = Mcp::start(&env, &["mcp", "serve", "--session", &id], Era::Modern).await;

    let call = {
        let mut params = CallToolRequestParams::new("shell".to_string());
        params = params.with_arguments(
            json!({"command": "touch ran.marker"})
                .as_object()
                .cloned()
                .unwrap(),
        );
        let peer = mcp.client.peer().clone();
        tokio::spawn(async move { peer.call_tool(params).await })
    };

    let asked = holder.until("BatchApprovalRequested").await;
    let items = asked["items"].as_array().expect("items");
    assert_eq!(items.len(), 1, "{asked}");
    assert_eq!(items[0]["tool_name"], "shell");
    assert_eq!(items[0]["args"]["command"], "touch ran.marker");
    assert!(
        !env.work_dir.join("ran.marker").exists(),
        "a held call must not run before the answer"
    );
    let progress = tokio::time::timeout(Duration::from_secs(10), mcp.progress.recv())
        .await
        .expect("progress while the approval waits")
        .expect("a message");
    assert_eq!(progress, "waiting for approval of shell");

    let approval_id = items[0]["approval_id"].as_str().expect("approval id");
    holder
        .send(json!({"BatchApprovalResponse": {
            "session_id": id,
            "decisions": {approval_id: {"approved": true}},
        }}))
        .await;

    let result = call.await.expect("join").expect("a call result");
    assert!(!is_error(&result), "{result:?}");
    assert!(env.work_dir.join("ran.marker").exists(), "the call ran");
    assert!(mcp.finish().await.success());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_denial_returns_the_reason_and_the_call_never_runs() {
    let env = Env::new(Script::new()).await;
    let _daemon = env.serve().await;
    let (mut holder, id) = Holder::open(&env, None).await;
    let mcp = Mcp::start(&env, &["mcp", "serve", "--session", &id], Era::Legacy).await;

    let call = {
        let params = CallToolRequestParams::new("shell".to_string()).with_arguments(
            json!({"command": "touch ran.marker"})
                .as_object()
                .cloned()
                .unwrap(),
        );
        let peer = mcp.client.peer().clone();
        tokio::spawn(async move { peer.call_tool(params).await })
    };
    let asked = holder.until("BatchApprovalRequested").await;
    let approval_id = asked["items"][0]["approval_id"].as_str().expect("id");
    holder
        .send(json!({"BatchApprovalResponse": {
            "session_id": id,
            "decisions": {approval_id: {"approved": false, "reason": "use the staging box"}},
        }}))
        .await;

    let result = call.await.expect("join").expect("a call result");
    assert!(is_error(&result), "{result:?}");
    let text = text_of(&result);
    assert!(text.contains("denied by the user"), "{text}");
    assert!(text.contains("use the staging box"), "{text}");
    assert!(!env.work_dir.join("ran.marker").exists());
    assert!(mcp.finish().await.success());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_policy_denial_is_an_error_result_with_the_policys_reason() {
    let env = Env::new(Script::new()).await;
    env.append_init_lua(
        r#"rb.permissions.get_mode("regular"):deny({
  id = "no-touch",
  when = { tool = "shell" },
  reason = "shell is off in this project",
})"#,
    );
    let _daemon = env.serve().await;
    let (_holder, id) = Holder::open(&env, None).await;
    let mcp = Mcp::start(&env, &["mcp", "serve", "--session", &id], Era::Modern).await;

    let result = mcp.call("shell", json!({"command": "true"})).await;

    assert!(is_error(&result), "{result:?}");
    assert!(
        text_of(&result).contains("shell is off in this project"),
        "{result:?}"
    );
    assert!(mcp.finish().await.success());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_call_that_asks_with_no_client_attached_is_denied_at_once() {
    let env = Env::new(Script::new()).await;
    let _daemon = env.serve().await;
    let (mut holder, id) = Holder::open(&env, None).await;
    // The connection holds the session without a client attached to it, as
    // `mcp serve` holds the session it makes: a detach alone would end it.
    holder
        .send(json!({"CloseSessionOnDisconnect": {"session_id": id}}))
        .await;
    holder
        .send(json!({"DetachSession": {"session_id": id}}))
        .await;
    holder.until("DetachAcknowledged").await;
    let mcp = Mcp::start(&env, &["mcp", "serve", "--session", &id], Era::Modern).await;

    let result = mcp
        .call("shell", json!({"command": "touch ran.marker"}))
        .await;

    assert!(is_error(&result), "{result:?}");
    assert!(text_of(&result).contains("no one is present"), "{result:?}");
    assert!(!env.work_dir.join("ran.marker").exists());
    assert!(mcp.finish().await.success());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn with_no_session_a_headless_one_serves_and_denies_what_would_ask() {
    let env = Env::new(Script::new()).await;
    env.write_file("note.txt", "hello\n");
    let mcp = Mcp::start(&env, &["mcp", "serve"], Era::Modern).await;

    let read = mcp.call("read_file", json!({"path": "note.txt"})).await;
    assert_eq!(text_of(&read), "1\thello");
    let shell = mcp
        .call("shell", json!({"command": "touch ran.marker"}))
        .await;
    assert!(is_error(&shell), "{shell:?}");
    assert!(text_of(&shell).contains("no one is present"), "{shell:?}");
    assert!(!env.work_dir.join("ran.marker").exists());
    let (status, stderr) = mcp.finish_with_stderr().await;
    assert!(status.success());

    // The session ends with its client.
    let id = stderr
        .lines()
        .find_map(|line| line.strip_prefix("rustbucket mcp: serving the tools of session "))
        .expect("the session is named on stderr")
        .trim()
        .to_string();
    let (mut holder, _) = Holder::open(&env, None).await;
    holder
        .send(json!({"GetSessionStatus": {"session_id": id}}))
        .await;
    let status = holder.until("SessionStatus").await;
    assert_eq!(status["live"], false, "{status}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_that_is_not_open_is_refused_with_how_to_open_it() {
    let env = Env::new(Script::new()).await;
    let _daemon = env.serve().await;
    let out = env
        .rb(&["mcp", "serve", "--session", "no-such-session"])
        .await;
    assert_ne!(out.code, Some(0));
    assert!(
        out.stderr.contains("not open in the daemon"),
        "stderr: {}",
        out.stderr
    );
    assert_eq!(out.stdout, "", "nothing but MCP messages on stdout");
}

/// Start a `shell` call that asks and wait until the holder is shown the
/// approval. Returns the approval's id and the call's handle.
async fn ask_for_shell(
    mcp: &Mcp,
    holder: &mut Holder,
    command: &str,
) -> (String, rmcp::service::RequestHandle<RoleClient>) {
    use rmcp::model::{ClientRequest, Request};
    use rmcp::service::PeerRequestOptions;
    let params = CallToolRequestParams::new("shell".to_string())
        .with_arguments(json!({ "command": command }).as_object().cloned().unwrap());
    let handle = mcp
        .client
        .peer()
        .send_request_with_option(
            ClientRequest::CallToolRequest(Request::new(params)),
            PeerRequestOptions::no_options(),
        )
        .await
        .expect("the request is sent");
    let asked = holder.until("BatchApprovalRequested").await;
    let id = asked["items"][0]["approval_id"]
        .as_str()
        .expect("approval id")
        .to_string();
    (id, handle)
}

/// Approve `approval_id` and return what the daemon says back to the holder
/// in the next second: the approval of a call that is gone is refused.
async fn approve_late(
    holder: &mut Holder,
    session_id: &str,
    approval_id: &str,
) -> Vec<(String, Value)> {
    holder
        .send(json!({"BatchApprovalResponse": {
            "session_id": session_id,
            "decisions": {approval_id: {"approved": true}},
        }}))
        .await;
    holder.drain(Duration::from_secs(1)).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_that_goes_away_takes_its_waiting_call_with_it() {
    let env = Env::new(Script::new()).await;
    let _daemon = env.serve().await;
    let (mut holder, id) = Holder::open(&env, None).await;
    let mcp = Mcp::start(&env, &["mcp", "serve", "--session", &id], Era::Modern).await;
    let (approval_id, _handle) = ask_for_shell(&mcp, &mut holder, "touch ran.marker").await;

    assert!(mcp.finish().await.success());
    let events = approve_late(&mut holder, &id, &approval_id).await;

    assert!(
        events.iter().any(|(name, body)| name == "Error"
            && body["message"]
                .as_str()
                .is_some_and(|m| m.contains("no tool approval is pending"))),
        "the approval has nothing to answer: {events:?}"
    );
    assert!(
        !env.work_dir.join("ran.marker").exists(),
        "the call went with its client"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelling_a_call_that_waits_withdraws_its_approval() {
    let env = Env::new(Script::new()).await;
    let _daemon = env.serve().await;
    let (mut holder, id) = Holder::open(&env, None).await;
    let mcp = Mcp::start(&env, &["mcp", "serve", "--session", &id], Era::Legacy).await;
    let (approval_id, handle) = ask_for_shell(&mcp, &mut holder, "touch ran.marker").await;

    handle
        .cancel(Some("not needed".to_string()))
        .await
        .expect("cancel");
    // The cancel crosses the shim and the daemon.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let events = approve_late(&mut holder, &id, &approval_id).await;

    assert!(
        events.iter().any(|(name, _)| name == "Error"),
        "the approval has nothing to answer: {events:?}"
    );
    assert!(!env.work_dir.join("ran.marker").exists());
    assert!(mcp.finish().await.success());
}

/// What a client that reduces the stream the way the TUI does shows: the
/// cards of the approvals it was told of.
fn show(view: &mut rb_client::view::SessionView, asked: Value) {
    let event = serde_json::from_value(json!({ "BatchApprovalRequested": asked }))
        .expect("an approval event");
    rb_client::view::reduce(view, event).expect("reduce");
}

/// Answer every card on screen with one approval, as the TUI does, and
/// clear them.
async fn approve_cards(
    holder: &mut Holder,
    session_id: &str,
    view: &mut rb_client::view::SessionView,
) {
    let decisions: serde_json::Map<String, Value> = view
        .approval
        .batch
        .drain(..)
        .map(|card| (card.approval_id, json!({"approved": true})))
        .collect();
    holder
        .send(json!({"BatchApprovalResponse": {
            "session_id": session_id,
            "decisions": decisions,
        }}))
        .await;
}

fn shell_call(
    mcp: &Mcp,
    command: &str,
) -> tokio::task::JoinHandle<Result<CallToolResult, rmcp::ServiceError>> {
    let params = CallToolRequestParams::new("shell".to_string())
        .with_arguments(json!({ "command": command }).as_object().cloned().unwrap());
    let peer = mcp.client.peer().clone();
    tokio::spawn(async move { peer.call_tool(params).await })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn calls_that_ask_together_are_all_shown_and_all_answered() {
    let env = Env::new(Script::new()).await;
    let _daemon = env.serve().await;
    let (mut holder, id) = Holder::open(&env, None).await;
    let mcp = Mcp::start(&env, &["mcp", "serve", "--session", &id], Era::Modern).await;
    let first = shell_call(&mcp, "touch first.marker");
    let second = shell_call(&mcp, "touch second.marker");

    // Each ask is its own event. The second must not replace the first.
    let mut view = rb_client::view::SessionView::default();
    for _ in 0..2 {
        show(&mut view, holder.until("BatchApprovalRequested").await);
    }
    let mut shown: Vec<&str> = view
        .approval
        .batch
        .iter()
        .map(|card| card.args["command"].as_str().unwrap())
        .collect();
    shown.sort();
    assert_eq!(shown, ["touch first.marker", "touch second.marker"]);

    approve_cards(&mut holder, &id, &mut view).await;
    for call in [first, second] {
        let result = tokio::time::timeout(Duration::from_secs(30), call)
            .await
            .expect("an answered call ends")
            .expect("join")
            .expect("a call result");
        assert!(!is_error(&result), "{result:?}");
    }
    assert!(env.work_dir.join("first.marker").exists());
    assert!(env.work_dir.join("second.marker").exists());
    assert!(mcp.finish().await.success());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_call_that_asks_while_a_turn_is_paused_is_shown_beside_the_turns_card() {
    let env = Env::new(
        Script::new()
            .tool("call_1", "shell", json!({"command": "touch turn.marker"}))
            .text("done"),
    )
    .await;
    let _daemon = env.serve().await;
    let (mut holder, id) = Holder::open(&env, None).await;
    let mcp = Mcp::start(&env, &["mcp", "serve", "--session", &id], Era::Legacy).await;
    let mut view = rb_client::view::SessionView::default();

    holder
        .send(json!({"SendMessage": {"session_id": id, "content": "make the marker"}}))
        .await;
    show(&mut view, holder.until("BatchApprovalRequested").await);
    let call = shell_call(&mcp, "touch served.marker");
    show(&mut view, holder.until("BatchApprovalRequested").await);
    let tools: Vec<&str> = view
        .approval
        .batch
        .iter()
        .map(|card| card.args["command"].as_str().unwrap())
        .collect();
    assert_eq!(
        tools,
        ["touch turn.marker", "touch served.marker"],
        "the turn's card first, and neither replaced the other"
    );

    approve_cards(&mut holder, &id, &mut view).await;
    let result = tokio::time::timeout(Duration::from_secs(30), call)
        .await
        .expect("an answered call ends")
        .expect("join")
        .expect("a call result");
    assert!(!is_error(&result), "{result:?}");
    holder.until("TurnReady").await;
    assert!(
        env.work_dir.join("turn.marker").exists(),
        "the turn went on"
    );
    assert!(env.work_dir.join("served.marker").exists());
    assert!(mcp.finish().await.success());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_that_attaches_later_is_shown_the_approvals_that_wait() {
    let env = Env::new(Script::new()).await;
    let _daemon = env.serve().await;
    let (mut holder, id) = Holder::open(&env, None).await;
    let mcp = Mcp::start(&env, &["mcp", "serve", "--session", &id], Era::Modern).await;
    let call = shell_call(&mcp, "touch ran.marker");
    let mut view = rb_client::view::SessionView::default();
    let asked = holder.until("BatchApprovalRequested").await;
    show(&mut view, asked.clone());

    // A second client missed the stream that asked.
    let mut late = Holder::connect(&env).await;
    late.send(json!({"AttachSession": {"session_id": id}}))
        .await;
    late.until("AttachAccepted").await;
    let shown = late.until("BatchApprovalRequested").await;
    assert_eq!(shown["items"].as_array().unwrap().len(), 1, "{shown}");
    assert_eq!(
        shown["items"][0]["approval_id"],
        asked["items"][0]["approval_id"]
    );
    assert_eq!(shown["items"][0]["served"], true);

    approve_cards(&mut holder, &id, &mut view).await;
    let result = call.await.expect("join").expect("a call result");
    assert!(!is_error(&result), "{result:?}");
    assert!(mcp.finish().await.success());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_headless_session_goes_when_its_process_is_killed() {
    use tokio::io::{AsyncBufReadExt, BufReader};
    let env = Env::new(Script::new()).await;
    let _daemon = env.serve().await;
    let mut mcp = Mcp::start(&env, &["mcp", "serve"], Era::Modern).await;
    let stderr = mcp.child.stderr.take().expect("stderr");
    let mut lines = BufReader::new(stderr).lines();
    let id = loop {
        let line = tokio::time::timeout(Duration::from_secs(10), lines.next_line())
            .await
            .expect("the session is named on stderr")
            .expect("read stderr")
            .expect("stderr stays open");
        if let Some(id) = line.strip_prefix("rustbucket mcp: serving the tools of session ") {
            break id.trim().to_string();
        }
    };
    let (mut holder, _) = Holder::open(&env, None).await;
    holder
        .send(json!({"GetSessionStatus": {"session_id": id}}))
        .await;
    assert_eq!(holder.until("SessionStatus").await["live"], true);

    // A client that kills the server gives it no time to close anything.
    mcp.child.kill().await.expect("kill rustbucket mcp serve");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        holder
            .send(json!({"GetSessionStatus": {"session_id": id}}))
            .await;
        if holder.until("SessionStatus").await["live"] == false {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the daemon kept the session of a process that is gone"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn a_reload_tells_the_client_that_the_tools_may_have_changed(era: Era) {
    let env = Env::new(Script::new()).await;
    let _daemon = env.serve().await;
    let (mut holder, id) = Holder::open(&env, None).await;
    let mut mcp = Mcp::start(&env, &["mcp", "serve", "--session", &id], era).await;
    let reload = json!({"ReloadPermissions": {"session_id": id}});

    match era {
        Era::Legacy => {
            // The shim watches once it has read the client's `initialized`,
            // which can come after the handshake returned here.
            let mut told = false;
            for _ in 0..50 {
                holder.send(reload.clone()).await;
                if tokio::time::timeout(Duration::from_millis(200), mcp.listed.recv())
                    .await
                    .is_ok()
                {
                    told = true;
                    break;
                }
            }
            assert!(told, "the client was told of the change");
        }
        Era::Modern => {
            let filter = rmcp::model::SubscriptionFilter::builder()
                .tools_list_changed()
                .build();
            let mut stream = mcp.client.peer().listen(filter).await.expect("subscribed");
            holder.send(reload).await;
            let note = tokio::time::timeout(Duration::from_secs(10), stream.next())
                .await
                .expect("the client is told of the change")
                .expect("a stream")
                .expect("a notification");
            assert!(
                matches!(
                    note,
                    rmcp::model::ServerNotification::ToolListChangedNotification(_)
                ),
                "{note:?}"
            );
        }
    }
    assert!(mcp.finish().await.success());
}
