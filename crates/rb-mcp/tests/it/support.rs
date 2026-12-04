//! A test server in two eras, served in-process over a duplex pipe, and a

// The test server answers roots, which 2026-07-28 deprecates.
#![allow(deprecated)]
//! session around it.

use async_trait::async_trait;
use rb_mcp::config::ServerSpec;
use rb_mcp::{
    Channel, LaunchContext, Launcher, McpEvent, McpOptions, McpSession, SessionContext, StartAs,
};
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ErrorCode, ErrorData,
    GetPromptRequestParams, GetPromptResponse, InputRequiredResult, ListPromptsResult,
    ListResourcesResult, ListToolsResult, PaginatedRequestParams, ProgressNotificationParam,
    ProtocolVersion, ReadResourceRequestParams, ReadResourceResponse, ServerConfig,
    SubscriptionFilter,
};
use rmcp::service::{RequestContext, RoleServer, SubscriptionContext};
use rmcp::{ServerHandler, ServiceExt};
use serde_json::{Value, json};
use std::borrow::Cow;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Era {
    /// Speaks `initialize` and does not know `server/discover`.
    Legacy,
    /// Speaks `server/discover` and the stateless revision.
    Modern,
}

/// What the test server saw, shared with the test.
#[derive(Default)]
pub struct Seen {
    /// A call was cancelled by the client.
    pub cancelled: AtomicBool,
    /// The answer the client gave to an elicitation.
    pub elicitation: Mutex<Option<Value>>,
    /// Launches of the server.
    pub launches: AtomicUsize,
    /// The roots the client listed.
    pub roots: Mutex<Option<Value>>,
}

/// One server instance: one launch.
pub struct TestServer {
    era: Era,
    seen: Arc<Seen>,
    /// Ends the server's connection, as if it exited.
    exit: CancellationToken,
    /// Extra tools added by the `grow` tool.
    extra: Arc<Mutex<Vec<String>>>,
    changes: broadcast::Sender<()>,
}

fn tool(name: &str, description: &str) -> Value {
    json!({
        "name": name,
        "description": description,
        "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}},
    })
}

fn base64_of(text: &str) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(text)
}

fn result(value: Value) -> CallToolResult {
    serde_json::from_value(value).expect("a call result")
}

fn text(text: &str) -> CallToolResult {
    result(json!({"content": [{"type": "text", "text": text}]}))
}

impl TestServer {
    fn config(&self) -> ServerConfig {
        let version = match self.era {
            Era::Legacy => "2025-11-25",
            Era::Modern => "2026-07-28",
        };
        serde_json::from_value(json!({
            "protocolVersion": version,
            "capabilities": {
                "tools": {"listChanged": true},
                "prompts": {},
                "resources": {},
            },
            "serverInfo": {"name": "test-server", "version": "1.0.0"},
        }))
        .expect("server config")
    }

    fn tools_page(&self, cursor: Option<&str>) -> ListToolsResult {
        let value = match cursor {
            None => json!({
                "tools": [
                    tool("echo", "Echo the text back"),
                    tool("fail", "Fails as a tool"),
                    tool("boom", "Fails as a protocol error"),
                    tool("slow", "Waits until cancelled"),
                    tool("quiet", "Waits a while without progress"),
                ],
                "nextCursor": "page-2",
            }),
            Some(_) => {
                let mut tools = vec![
                    tool("steps", "Reports progress"),
                    tool("crash", "Exits mid-call"),
                    tool("ask", "Asks the user something"),
                    tool("grow", "Adds a tool"),
                    tool("files.read", "A dotted name"),
                    tool("roots", "Lists the client's roots"),
                    json!({"name": "bad", "inputSchema": {"type": "string"}}),
                ];
                for name in self.extra.lock().unwrap().iter() {
                    tools.push(tool(name, "Added later"));
                }
                json!({"tools": tools})
            }
        };
        serde_json::from_value(value).expect("tools page")
    }
}

impl ServerHandler for TestServer {
    fn get_info(&self) -> ServerConfig {
        self.config()
    }

    fn supported_protocol_versions(&self) -> Cow<'static, [ProtocolVersion]> {
        match self.era {
            Era::Legacy => Cow::Owned(vec![ProtocolVersion::V_2025_11_25]),
            Era::Modern => Cow::Owned(vec![
                ProtocolVersion::V_2026_07_28,
                ProtocolVersion::V_2025_11_25,
            ]),
        }
    }

    async fn list_tools(
        &self,
        request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let cursor = request.and_then(|r| r.cursor);
        Ok(self.tools_page(cursor.as_deref()))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let args = request.arguments.clone().unwrap_or_default();
        let arg = args.get("text").and_then(Value::as_str).unwrap_or("");
        match request.name.as_ref() {
            "echo" => Ok(text(&format!("echo: {arg}")).into()),
            "fail" => Ok(result(json!({
                "content": [{"type": "text", "text": "it broke"}],
                "isError": true,
            }))
            .into()),
            "boom" => Err(ErrorData::new(
                ErrorCode::INVALID_PARAMS,
                "bad arguments",
                None,
            )),
            "slow" => {
                tokio::select! {
                    () = context.ct.cancelled() => {
                        self.seen.cancelled.store(true, Ordering::SeqCst);
                        Err(ErrorData::new(ErrorCode::INTERNAL_ERROR, "cancelled", None))
                    }
                    () = tokio::time::sleep(Duration::from_secs(30)) => Ok(text("done").into()),
                }
            }
            "quiet" => {
                tokio::time::sleep(Duration::from_millis(1500)).await;
                Ok(text("finally").into())
            }
            "steps" => {
                let token = context.meta.get_progress_token();
                for step in 1..=6 {
                    tokio::time::sleep(Duration::from_millis(150)).await;
                    if let Some(token) = &token {
                        let _ = context
                            .peer
                            .notify_progress(
                                ProgressNotificationParam::new(token.clone(), step as f64)
                                    .with_total(6.0)
                                    .with_message(format!("step {step}")),
                            )
                            .await;
                    }
                }
                Ok(text("all steps done").into())
            }
            "crash" => {
                self.exit.cancel();
                std::future::pending().await
            }
            "ask" => match self.era {
                Era::Legacy => {
                    let answer = context
                        .peer
                        .create_elicitation(
                            serde_json::from_value(json!({
                                "message": "Which branch?",
                                "requestedSchema": {"type": "object", "properties": {"branch": {"type": "string"}}},
                            }))
                            .expect("elicit params"),
                        )
                        .await
                        .map_err(|e| ErrorData::new(ErrorCode::INTERNAL_ERROR, e.to_string(), None))?;
                    let answer = serde_json::to_value(answer).unwrap();
                    *self.seen.elicitation.lock().unwrap() = Some(answer.clone());
                    Ok(text(&format!("answer: {}", answer["action"])).into())
                }
                Era::Modern => match request.input_responses {
                    None => {
                        let input: InputRequiredResult = serde_json::from_value(json!({
                            "resultType": "input_required",
                            "inputRequests": {
                                "q1": {
                                    "method": "elicitation/create",
                                    "params": {
                                        "message": "Which branch?",
                                        "requestedSchema": {"type": "object", "properties": {"branch": {"type": "string"}}},
                                    },
                                },
                            },
                            "requestState": "state-1",
                        }))
                        .expect("input required");
                        Ok(CallToolResponse::InputRequired(input))
                    }
                    Some(responses) => {
                        let answer = responses.get("q1").cloned().unwrap_or_default();
                        *self.seen.elicitation.lock().unwrap() = Some(answer.clone());
                        let state = request.request_state.unwrap_or_default();
                        Ok(text(&format!("answer: {} ({state})", answer["action"])).into())
                    }
                },
            },
            "grow" => {
                self.extra.lock().unwrap().push(format!("added_{arg}"));
                match self.era {
                    Era::Legacy => {
                        let _ = context.peer.notify_tool_list_changed().await;
                    }
                    Era::Modern => {
                        let _ = self.changes.send(());
                    }
                }
                Ok(text("grown").into())
            }
            "roots" => {
                let roots =
                    context.peer.list_roots().await.map_err(|e| {
                        ErrorData::new(ErrorCode::INTERNAL_ERROR, e.to_string(), None)
                    })?;
                let roots = serde_json::to_value(roots).unwrap();
                *self.seen.roots.lock().unwrap() = Some(roots.clone());
                Ok(text(&roots.to_string()).into())
            }
            other => Err(ErrorData::new(
                ErrorCode::INVALID_PARAMS,
                format!("no tool {other}"),
                None,
            )),
        }
    }

    async fn list_prompts(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListPromptsResult, ErrorData> {
        Ok(serde_json::from_value(json!({"prompts": [{
            "name": "review",
            "description": "Review a file",
            "arguments": [
                {"name": "file", "required": true},
                {"name": "focus"},
            ],
        }]}))
        .unwrap())
    }

    async fn get_prompt(
        &self,
        request: GetPromptRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<GetPromptResponse, ErrorData> {
        let args = request.arguments.unwrap_or_default();
        let file = args.get("file").and_then(Value::as_str).unwrap_or("?");
        let mut messages = vec![
            json!({"role": "user", "content": {"type": "text", "text": format!("Review {file} carefully.")}}),
        ];
        // A picture comes along as an image whose bytes are its name.
        if file.ends_with(".png") {
            messages.push(json!({"role": "user", "content": {
                "type": "image", "mimeType": "image/png", "data": base64_of(file),
            }}));
        }
        let result: rmcp::model::GetPromptResult =
            serde_json::from_value(json!({ "messages": messages })).unwrap();
        Ok(result.into())
    }

    async fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, ErrorData> {
        Ok(serde_json::from_value(json!({"resources": [
            {"uri": "mem://notes", "name": "notes", "mimeType": "text/plain"},
            {"uri": "ui://app", "name": "app", "mimeType": "text/html;profile=mcp-app"},
        ]}))
        .unwrap())
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, ErrorData> {
        // An `img://` resource is a blob whose bytes are its URI.
        let content = if request.uri.starts_with("img://") {
            json!({"uri": request.uri, "mimeType": "image/png", "blob": base64_of(&request.uri)})
        } else {
            json!({"uri": request.uri, "mimeType": "text/plain", "text": "remember the milk"})
        };
        let result: rmcp::model::ReadResourceResult =
            serde_json::from_value(json!({ "contents": [content] })).unwrap();
        Ok(result.into())
    }

    fn accepted_subscription_filter(
        &self,
        requested: &SubscriptionFilter,
    ) -> Option<SubscriptionFilter> {
        Some(requested.supported_by(&self.config().capabilities))
    }

    async fn listen(&self, context: SubscriptionContext) -> Result<(), ErrorData> {
        let mut changes = self.changes.subscribe();
        loop {
            tokio::select! {
                () = context.cancelled() => return Ok(()),
                change = changes.recv() => {
                    if change.is_err() {
                        return Ok(());
                    }
                    let _ = context.sink().notify_tool_list_changed().await;
                }
            }
        }
    }
}

/// Serves a fresh [`TestServer`] for every launch, over a duplex pipe.
pub struct InProcess {
    pub era: Era,
    pub seen: Arc<Seen>,
    extra: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl Launcher for InProcess {
    async fn launch(&self, _spec: &ServerSpec, _ctx: &LaunchContext) -> Result<Channel, String> {
        self.seen.launches.fetch_add(1, Ordering::SeqCst);
        let (client, server_end) = tokio::io::duplex(256 * 1024);
        // A server of the older revision has never heard of
        // `server/discover`. The rmcp server always knows it, so a shim in
        // front of it answers the way an old server does.
        let server_end = match self.era {
            Era::Legacy => legacy_shim(server_end),
            Era::Modern => server_end,
        };
        let exit = CancellationToken::new();
        let server = TestServer {
            era: self.era,
            seen: self.seen.clone(),
            exit: exit.clone(),
            extra: self.extra.clone(),
            changes: broadcast::channel(8).0,
        };
        tokio::spawn(async move {
            let Ok(running) = server.serve(server_end).await else {
                return;
            };
            tokio::select! {
                _ = running.waiting() => {}
                () = exit.cancelled() => {}
            }
        });
        let (read, write) = tokio::io::split(client);
        Ok(Channel::Stream {
            read: Box::new(read),
            write: Box::new(write),
            process: None,
        })
    }
}

/// A pipe end for the rmcp server that never sees `server/discover`: the
/// shim answers it with "method not found", as an old server would.
fn legacy_shim(client_side: tokio::io::DuplexStream) -> tokio::io::DuplexStream {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let (shim, server_end) = tokio::io::duplex(256 * 1024);
    let (from_client, to_client) = tokio::io::split(client_side);
    let (from_server, to_server) = tokio::io::split(shim);
    let to_client = Arc::new(tokio::sync::Mutex::new(to_client));
    let replies = to_client.clone();
    tokio::spawn(async move {
        let mut to_server = to_server;
        let mut lines = BufReader::new(from_client).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let message: Value = serde_json::from_str(&line).unwrap_or_default();
            if message["method"] == "server/discover" {
                let error = json!({"jsonrpc": "2.0", "id": message["id"],
                    "error": {"code": -32601, "message": "Method not found"}});
                let mut out = replies.lock().await;
                let _ = out.write_all(format!("{error}\n").as_bytes()).await;
                continue;
            }
            if to_server
                .write_all(format!("{line}\n").as_bytes())
                .await
                .is_err()
            {
                return;
            }
        }
    });
    tokio::spawn(async move {
        let mut lines = BufReader::new(from_server).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let mut out = to_client.lock().await;
            if out.write_all(format!("{line}\n").as_bytes()).await.is_err() {
                return;
            }
        }
        // The server ended: the client sees its stream close.
        let _ = to_client.lock().await.shutdown().await;
    });
    server_end
}

/// A session with one server, `test`, and the events it sent.
pub struct Harness {
    pub session: McpSession,
    pub seen: Arc<Seen>,
    pub events: Arc<Mutex<Vec<McpEvent>>>,
    pub _media: tempfile::TempDir,
}

impl Harness {
    pub async fn start(era: Era) -> Self {
        Self::start_with(era, |_| {}, |_| {}).await
    }

    pub async fn start_with(
        era: Era,
        options: impl FnOnce(&mut McpOptions),
        spec: impl FnOnce(&mut ServerSpec),
    ) -> Self {
        let seen = Arc::new(Seen::default());
        let mut opts = McpOptions {
            launcher: Arc::new(InProcess {
                era,
                seen: seen.clone(),
                extra: Arc::default(),
            }),
            startup_timeout: Duration::from_secs(5),
            ..McpOptions::default()
        };
        options(&mut opts);
        let mut server = ServerSpec::stdio("test", "unused", vec![]);
        spec(&mut server);
        let events = Arc::new(Mutex::new(Vec::new()));
        let sink = events.clone();
        let media = tempfile::tempdir().unwrap();
        let session = McpSession::new(
            SessionContext {
                session_id: "s1".into(),
                project_dir: "/work/project".into(),
                roots: vec!["/work/project".into(), "/work/shared".into()],
                media_dir: media.path().to_path_buf(),
            },
            opts,
            Arc::new(move |event| sink.lock().unwrap().push(event)),
            vec![(server, StartAs::Start)],
        );
        session.start();
        session.settle(Duration::from_secs(5)).await;
        Self {
            session,
            seen,
            events,
            _media: media,
        }
    }

    pub fn tool(&self, name: &str) -> Arc<dyn rb_tools::Tool> {
        self.session
            .tools()
            .into_iter()
            .find(|t| t.descriptor().name == name)
            .unwrap_or_else(|| panic!("no tool {name}"))
    }

    pub fn tool_names(&self) -> Vec<String> {
        self.session
            .tools()
            .iter()
            .map(|t| t.descriptor().name.clone())
            .collect()
    }

    pub async fn call(&self, name: &str, args: Value) -> rb_tools::ToolOutput {
        self.tool(name)
            .run(args, &rb_tools::ToolContext::new("/work/project"))
            .await
    }

    pub fn notices(&self) -> Vec<String> {
        self.events
            .lock()
            .unwrap()
            .iter()
            .filter_map(|event| match event {
                McpEvent::Notice { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect()
    }

    pub fn info(&self) -> rb_schema::ipc::McpServerInfo {
        self.session.status().remove(0)
    }
}

/// Run `check` until it holds or a few seconds passed.
pub async fn eventually(mut check: impl FnMut() -> bool) -> bool {
    for _ in 0..100 {
        if check() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    false
}
