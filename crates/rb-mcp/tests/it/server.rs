//! The MCP server over a fake host: an rmcp client of each era against it.

use async_trait::async_trait;
use base64::Engine as _;
use rb_mcp::server::{
    BindingId, CallCtx, CallFailure, Connection, ServeOptions, ToolHost, ToolServer, serve_on,
};
use rb_schema::tool::{ToolCategory, ToolDescriptor, ToolPermissionSpec};
use rb_tools::ToolOutput;
use rmcp::model::{
    CallToolRequestParams, ClientRequest, ProgressNotificationParam, ProtocolVersion, Request,
    ServerResult,
};
use rmcp::service::{NotificationContext, PeerRequestOptions, RoleClient, RunningService};
use rmcp::{ClientHandler, ClientLifecycleMode, ClientServiceExt};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;

#[derive(Clone, Copy, Debug)]
enum Era {
    Legacy,
    Modern,
}

/// One call as the host saw it: binding, tool, arguments, tool use id.
type SeenCall = (String, String, Value, Option<String>);

/// What the host saw of the calls.
struct Seen {
    calls: Mutex<Vec<SeenCall>>,
    cancelled: Mutex<bool>,
    /// Moves when the host's tool list changes.
    changes: tokio::sync::watch::Sender<u64>,
}

impl Default for Seen {
    fn default() -> Self {
        Self {
            calls: Mutex::default(),
            cancelled: Mutex::default(),
            changes: tokio::sync::watch::channel(0).0,
        }
    }
}

struct FakeHost {
    seen: Arc<Seen>,
    /// Whether the host says when its list changes.
    signals: bool,
}

fn descriptor(name: &str, category: ToolCategory) -> ToolDescriptor {
    ToolDescriptor {
        name: name.to_string(),
        description: format!("the {name} tool"),
        input_schema: json!({"type": "object", "properties": {"text": {"type": "string"}}}),
        category,
        permission: ToolPermissionSpec {
            category,
            params: vec![],
        },
        concurrency: Default::default(),
    }
}

#[async_trait]
impl ToolHost for FakeHost {
    async fn list_tools(&self, binding: &BindingId) -> Result<Vec<ToolDescriptor>, String> {
        if binding.0 == "gone" {
            return Err("no such session".to_string());
        }
        Ok(vec![
            descriptor("read_file", ToolCategory::Read),
            descriptor("edit_file", ToolCategory::Write),
            descriptor("shell", ToolCategory::Execute),
            descriptor("web_fetch", ToolCategory::Network),
        ])
    }

    fn tools_changed(&self, _binding: &BindingId) -> Option<tokio::sync::watch::Receiver<u64>> {
        self.signals.then(|| self.seen.changes.subscribe())
    }

    async fn call_tool(
        &self,
        binding: &BindingId,
        name: &str,
        arguments: Value,
        ctx: CallCtx,
    ) -> Result<ToolOutput, CallFailure> {
        self.seen.calls.lock().unwrap().push((
            binding.0.clone(),
            name.to_string(),
            arguments.clone(),
            ctx.tool_use_id.clone(),
        ));
        match name {
            "read_file" => Ok(ToolOutput::ok(format!("read {}", arguments["text"]))),
            "picture" => {
                let mut output =
                    ToolOutput::ok("[image file shot.png: png. The picture is attached.]");
                output.images.push(rb_tools::ToolImage {
                    name: Some("shot.png".to_string()),
                    media_type: "image/png".to_string(),
                    data: b"\x89PNG fake".to_vec(),
                });
                Ok(output)
            }
            "shell" => Ok(ToolOutput::error(
                "Tool call denied: it needs approval and no one is present to give it.",
            )),
            "waits" => {
                (ctx.progress)("waiting for approval of shell".to_string());
                tokio::select! {
                    () = ctx.cancel.cancelled() => {
                        *self.seen.cancelled.lock().unwrap() = true;
                        Ok(ToolOutput::error("cancelled"))
                    }
                    () = tokio::time::sleep(Duration::from_secs(30)) => Ok(ToolOutput::ok("late")),
                }
            }
            "silent" => {
                tokio::time::sleep(Duration::from_millis(600)).await;
                Ok(ToolOutput::ok("finally"))
            }
            "bad" => Err(CallFailure::BadArguments("text must be a string".into())),
            "broken" => Err(CallFailure::Failed("the session is gone".into())),
            _ => Err(CallFailure::UnknownTool),
        }
    }
}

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

struct Harness {
    client: RunningService<RoleClient, Client>,
    progress: mpsc::UnboundedReceiver<String>,
    /// One for each `notifications/tools/list_changed` the client got on the
    /// connection.
    listed: mpsc::UnboundedReceiver<()>,
    seen: Arc<Seen>,
    _server: Connection,
    cut: tokio::task::JoinHandle<()>,
}

impl Harness {
    async fn start(era: Era) -> Self {
        Self::start_with(era, ServeOptions::default()).await
    }

    async fn start_with(era: Era, options: ServeOptions) -> Self {
        Self::start_host(era, options, true).await
    }

    async fn start_host(era: Era, options: ServeOptions, signals: bool) -> Self {
        let seen = Arc::new(Seen::default());
        let host = Arc::new(FakeHost {
            seen: seen.clone(),
            signals,
        });
        let server = ToolServer::new(host, BindingId::new("s1"), options);
        // What the client writes passes a relay the test can cut, which ends
        // the server's input as a client that vanished does.
        let (client_write, mut relay_in) = tokio::io::duplex(64 * 1024);
        let (mut relay_out, server_read) = tokio::io::duplex(64 * 1024);
        let cut = tokio::spawn(async move {
            let _ = tokio::io::copy(&mut relay_in, &mut relay_out).await;
        });
        let (server_write, client_read) = tokio::io::duplex(64 * 1024);
        let (progress_tx, progress) = mpsc::unbounded_channel();
        let (listed_tx, listed) = mpsc::unbounded_channel();
        let lifecycle = match era {
            Era::Legacy => ClientLifecycleMode::Initialize,
            Era::Modern => ClientLifecycleMode::Discover {
                preferred_versions: vec![ProtocolVersion::V_2026_07_28],
            },
        };
        // The server's handshake waits for the client's opening, so both
        // sides start together.
        let (server, client) = tokio::join!(
            serve_on(server, server_read, server_write),
            Client {
                progress: progress_tx,
                listed: listed_tx,
            }
            .serve_with_lifecycle((client_read, client_write), lifecycle),
        );
        Self {
            client: client.expect("the client connects"),
            progress,
            listed,
            seen,
            _server: server.expect("the server serves"),
            cut,
        }
    }

    /// Call `name` with the extra `_meta` keys.
    async fn call(
        &self,
        name: &str,
        arguments: Value,
        meta: Value,
    ) -> Result<rmcp::model::CallToolResult, rmcp::ServiceError> {
        let handle = self.start_call(name, arguments, meta).await;
        match handle.await_response().await? {
            ServerResult::CallToolResult(result) => Ok(result),
            other => panic!("not a call result: {other:?}"),
        }
    }

    async fn start_call(
        &self,
        name: &str,
        arguments: Value,
        meta: Value,
    ) -> rmcp::service::RequestHandle<RoleClient> {
        let mut params = CallToolRequestParams::new(name.to_string());
        if let Value::Object(map) = arguments {
            params = params.with_arguments(map);
        }
        let mut options = PeerRequestOptions::no_options();
        if let Value::Object(map) = meta {
            options.meta = Some(serde_json::from_value(Value::Object(map)).expect("meta"));
        }
        self.client
            .peer()
            .send_request_with_option(
                ClientRequest::CallToolRequest(Request::new(params)),
                options,
            )
            .await
            .expect("the request is sent")
    }
}

fn text_of(result: &rmcp::model::CallToolResult) -> String {
    let content = serde_json::to_value(&result.content).unwrap();
    content[0]["text"].as_str().unwrap_or_default().to_string()
}

/// One test per era for each scenario.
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
    the_tools_come_with_annotations_from_their_categories,
    a_call_returns_the_text_and_the_host_sees_what_was_sent,
    a_refusal_is_an_error_result_with_its_reason,
    a_picture_in_a_result_reaches_the_client_as_image_content,
    an_unknown_tool_and_bad_arguments_are_protocol_errors,
    the_tool_use_id_in_meta_reaches_the_host,
    a_waiting_call_sends_progress_and_the_client_can_cancel_it,
    a_silent_call_sends_a_heartbeat,
    a_vanished_client_cancels_the_calls_the_host_still_runs,
    a_change_of_the_tools_is_told_to_the_client,
    a_host_that_never_signals_makes_no_list_changed_promise,
);

async fn the_tools_come_with_annotations_from_their_categories(era: Era) {
    let h = Harness::start(era).await;
    let tools = h.client.peer().list_all_tools().await.expect("tools");
    let tools = serde_json::to_value(&tools).unwrap();
    let by_name = |name: &str| {
        tools
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == name)
            .unwrap_or_else(|| panic!("no tool {name} in {tools}"))
            .clone()
    };
    assert_eq!(tools.as_array().unwrap().len(), 4);
    assert_eq!(by_name("read_file")["annotations"]["readOnlyHint"], true);
    assert_eq!(by_name("read_file")["description"], "the read_file tool");
    assert_eq!(by_name("read_file")["inputSchema"]["type"], "object");
    assert_eq!(by_name("edit_file")["annotations"]["destructiveHint"], true);
    assert_eq!(by_name("shell")["annotations"]["destructiveHint"], true);
    assert_eq!(by_name("web_fetch")["annotations"]["openWorldHint"], true);
    assert_eq!(by_name("web_fetch")["annotations"]["readOnlyHint"], false);
}

async fn a_call_returns_the_text_and_the_host_sees_what_was_sent(era: Era) {
    let h = Harness::start(era).await;
    let result = h
        .call("read_file", json!({"text": "a.rs"}), json!({}))
        .await
        .expect("the call");
    assert_eq!(text_of(&result), "read \"a.rs\"");
    assert_ne!(result.is_error, Some(true));
    let calls = h.seen.calls.lock().unwrap().clone();
    assert_eq!(
        calls,
        [(
            "s1".to_string(),
            "read_file".to_string(),
            json!({"text": "a.rs"}),
            None
        )]
    );
}

async fn a_picture_in_a_result_reaches_the_client_as_image_content(era: Era) {
    let h = Harness::start(era).await;
    let result = h
        .call("picture", json!({}), json!({}))
        .await
        .expect("the call");
    let content = serde_json::to_value(&result.content).unwrap();
    assert_eq!(content.as_array().unwrap().len(), 2, "{content}");
    assert_eq!(content[0]["type"], "text");
    assert!(
        content[0]["text"].as_str().unwrap().contains("attached"),
        "{content}"
    );
    assert_eq!(content[1]["type"], "image");
    assert_eq!(content[1]["mimeType"], "image/png");
    assert_eq!(
        content[1]["data"],
        base64::engine::general_purpose::STANDARD.encode(b"\x89PNG fake")
    );
}

async fn a_refusal_is_an_error_result_with_its_reason(era: Era) {
    let h = Harness::start(era).await;
    let result = h
        .call("shell", json!({"text": "ls"}), json!({}))
        .await
        .expect("a refusal is a result, not a protocol error");
    assert_eq!(result.is_error, Some(true));
    assert!(text_of(&result).contains("needs approval"), "{result:?}");
}

async fn an_unknown_tool_and_bad_arguments_are_protocol_errors(era: Era) {
    let h = Harness::start(era).await;
    for (name, expected) in [
        ("nope", "unknown tool: nope"),
        ("bad", "text must be a string"),
        ("broken", "the session is gone"),
    ] {
        let error = h
            .call(name, json!({}), json!({}))
            .await
            .expect_err("a protocol error");
        let message = error.to_string();
        assert!(message.contains(expected), "{name}: {message}");
    }
}

async fn the_tool_use_id_in_meta_reaches_the_host(era: Era) {
    let h = Harness::start(era).await;
    h.call(
        "read_file",
        json!({}),
        json!({"claudecode/toolUseId": "toolu_01"}),
    )
    .await
    .expect("the call");
    h.call(
        "read_file",
        json!({}),
        json!({"rustbucket/toolUseId": "toolu_02"}),
    )
    .await
    .expect("the call");
    let ids: Vec<Option<String>> = h
        .seen
        .calls
        .lock()
        .unwrap()
        .iter()
        .map(|c| c.3.clone())
        .collect();
    assert_eq!(
        ids,
        [Some("toolu_01".to_string()), Some("toolu_02".to_string())]
    );
}

async fn a_waiting_call_sends_progress_and_the_client_can_cancel_it(era: Era) {
    let mut h = Harness::start(era).await;
    let handle = h.start_call("waits", json!({}), json!({})).await;
    let message = tokio::time::timeout(Duration::from_secs(5), h.progress.recv())
        .await
        .expect("progress arrives")
        .expect("a message");
    assert_eq!(message, "waiting for approval of shell");
    handle
        .cancel(Some("done waiting".into()))
        .await
        .expect("cancel");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !*h.seen.cancelled.lock().unwrap() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the host never saw the cancel"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn a_silent_call_sends_a_heartbeat(era: Era) {
    let mut h = Harness::start_with(
        era,
        ServeOptions {
            heartbeat: Duration::from_millis(100),
        },
    )
    .await;
    let result = h
        .call("silent", json!({}), json!({}))
        .await
        .expect("the call");
    assert_eq!(text_of(&result), "finally");
    let mut beats = 0;
    while let Ok(message) = h.progress.try_recv() {
        assert_eq!(message, "still running");
        beats += 1;
    }
    assert!(beats >= 2, "{beats} heartbeats in 600 ms");
}

async fn a_vanished_client_cancels_the_calls_the_host_still_runs(era: Era) {
    let h = Harness::start(era).await;
    let _handle = h.start_call("waits", json!({}), json!({})).await;
    let seen = h.seen.clone();
    while seen.calls.lock().unwrap().is_empty() {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let Harness { _server, cut, .. } = h;
    let waiting = tokio::spawn(_server.wait());
    // The client vanishes: the server's input ends.
    cut.abort();
    // The SDK keeps the connection a few seconds after the stream ends. The
    // host is told at once.
    let deadline = tokio::time::Instant::now() + Duration::from_millis(1000);
    while !*seen.cancelled.lock().unwrap() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the host was never told to stop"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::time::timeout(Duration::from_secs(10), waiting)
        .await
        .expect("the server ends with its client")
        .expect("wait");
}

/// Whether the server's capabilities, as the client read them, promise
/// `tools/list_changed`.
fn promises_list_changed(h: &Harness) -> bool {
    let info = h.client.peer().peer_info().expect("the handshake's info");
    let info = serde_json::to_value(&*info).unwrap();
    let capabilities = &info["capabilities"]["tools"]["listChanged"];
    capabilities == &Value::Bool(true)
}

async fn a_change_of_the_tools_is_told_to_the_client(era: Era) {
    let mut h = Harness::start(era).await;
    assert!(promises_list_changed(&h));
    let change = |h: &Harness| {
        h.seen.changes.send_modify(|count| *count += 1);
    };
    match era {
        // The legacy era notifies on the connection.
        Era::Legacy => {
            // The server watches once it has read the client's `initialized`,
            // which can come after the handshake returns here. A change from
            // before is no news: the client lists the tools after it.
            let mut told = false;
            for _ in 0..50 {
                change(&h);
                if tokio::time::timeout(Duration::from_millis(100), h.listed.recv())
                    .await
                    .is_ok()
                {
                    told = true;
                    break;
                }
            }
            assert!(told, "the client is told");
            // Settle what the loop above queued, then change once more.
            tokio::time::sleep(Duration::from_millis(200)).await;
            while h.listed.try_recv().is_ok() {}
            change(&h);
            tokio::time::timeout(Duration::from_secs(5), h.listed.recv())
                .await
                .expect("and told again")
                .expect("a notification");
        }
        // The modern one notifies on the stream the client opens.
        Era::Modern => {
            let filter = rmcp::model::SubscriptionFilter::builder()
                .tools_list_changed()
                .build();
            let mut stream = h.client.peer().listen(filter).await.expect("subscribed");
            assert_eq!(stream.acknowledged().tools_list_changed, Some(true));
            change(&h);
            let note = tokio::time::timeout(Duration::from_secs(5), stream.next())
                .await
                .expect("the client is told")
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
}

async fn a_host_that_never_signals_makes_no_list_changed_promise(era: Era) {
    let mut h = Harness::start_host(era, ServeOptions::default(), false).await;
    assert!(!promises_list_changed(&h));
    h.seen.changes.send_modify(|count| *count += 1);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(h.listed.try_recv().is_err(), "nothing was promised");
}
