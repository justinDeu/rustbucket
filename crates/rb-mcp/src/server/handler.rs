//! The rmcp handler over a [`ToolHost`]: tool list, call, progress and
//! cancellation.

use super::{BindingId, CallCtx, CallFailure, ProgressSink, ToolHost};
use rb_schema::tool::{ToolCategory, ToolDescriptor};
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ErrorCode, ErrorData, Implementation,
    ListToolsResult, PaginatedRequestParams, ProgressNotificationParam, ServerCapabilities,
    ServerConfig, ServerNotification, SubscriptionFilter, ToolListChangedNotification,
};
use rmcp::service::{
    NotificationContext, RequestContext, RoleServer, RunningService, SubscriptionContext,
};
use rmcp::{ServerHandler, ServiceExt};
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio_util::sync::CancellationToken;

/// The `_meta` keys a client names the transcript's `tool_use` by. Claude
/// Code sends `claudecode/toolUseId`, and `rustbucket/toolUseId` is for the clients
/// that follow rustbucket.
const TOOL_USE_ID_KEYS: [&str; 2] = ["rustbucket/toolUseId", "claudecode/toolUseId"];

/// What a client reads when the host could not even try a call.
const FAILED_PREFIX: &str = "the tool host failed";

#[derive(Clone, Debug)]
pub struct ServeOptions {
    /// How often a call that has said nothing sends the client a progress
    /// notification, when the client asked for them. Claude Code ends a
    /// stdio call that is silent for 30 minutes and a network one after 5.
    pub heartbeat: Duration,
}

impl Default for ServeOptions {
    fn default() -> Self {
        Self {
            heartbeat: Duration::from_secs(30),
        }
    }
}

/// The MCP server of one binding.
#[derive(Clone)]
pub struct ToolServer {
    host: Arc<dyn ToolHost>,
    binding: BindingId,
    options: ServeOptions,
    /// Cancelled when the connection ends, so a call a host still runs is
    /// told to stop.
    closed: CancellationToken,
}

impl ToolServer {
    pub fn new(host: Arc<dyn ToolHost>, binding: BindingId, options: ServeOptions) -> Self {
        Self {
            host,
            binding,
            options,
            closed: CancellationToken::new(),
        }
    }
}

/// A server on a byte channel. Dropping it ends the connection and cancels
/// the calls a host still runs for it.
pub struct Connection {
    running: Option<RunningService<RoleServer, ToolServer>>,
    closed: CancellationToken,
}

impl Connection {
    /// Wait until the client goes away or the channel closes.
    pub async fn wait(mut self) {
        if let Some(running) = self.running.take() {
            let _ = running.waiting().await;
        }
    }

    /// Stop serving. The calls still running are cancelled.
    pub fn cancel(&self) {
        self.closed.cancel();
        if let Some(running) = &self.running {
            running.cancellation_token().cancel();
        }
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.closed.cancel();
    }
}

/// A task that ends with the call it serves, whether the call returns or is
/// dropped.
struct EndsWithCall(tokio::task::JoinHandle<()>);

impl Drop for EndsWithCall {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// A reader that cancels `closed` when its stream ends. The SDK holds a
/// connection open for a few seconds after its client went away, to flush
/// answers no one reads, and a call a host still runs should stop at once.
struct EndWatch<R> {
    inner: R,
    closed: CancellationToken,
}

impl<R: AsyncRead + Unpin> AsyncRead for EndWatch<R> {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let poll = std::pin::Pin::new(&mut self.inner).poll_read(cx, buf);
        match &poll {
            std::task::Poll::Ready(Ok(())) if buf.filled().len() == before => {
                self.closed.cancel();
            }
            std::task::Poll::Ready(Err(_)) => self.closed.cancel(),
            _ => {}
        }
        poll
    }
}

/// Serve `server` over `read` and `write`, which carry JSON-RPC lines.
/// Returns once the client has opened the connection. The calls still
/// running when the client goes away are cancelled.
pub async fn serve_on<R, W>(server: ToolServer, read: R, write: W) -> Result<Connection, String>
where
    R: AsyncRead + Send + Unpin + 'static,
    W: AsyncWrite + Send + Unpin + 'static,
{
    let closed = server.closed.clone();
    let read = EndWatch {
        inner: read,
        closed: closed.clone(),
    };
    let running = server
        .serve((read, write))
        .await
        .map_err(|e| format!("the MCP handshake failed: {e}"))?;
    Ok(Connection {
        running: Some(running),
        closed,
    })
}

fn protocol_error(code: ErrorCode, message: impl Into<String>) -> ErrorData {
    ErrorData::new(code, message.into(), None)
}

/// The MCP tool a descriptor stands for. The annotations follow the
/// descriptor's category: reading is read-only, writing and running are
/// destructive, and the network is an open world.
fn mcp_tool(descriptor: &ToolDescriptor) -> Value {
    let mut annotations = json!({});
    match descriptor.category {
        ToolCategory::Read => annotations["readOnlyHint"] = json!(true),
        // A script's own tool says nothing about what it changes: assume the
        // worst, as for a write.
        ToolCategory::Write | ToolCategory::Execute | ToolCategory::Other => {
            annotations["readOnlyHint"] = json!(false);
            annotations["destructiveHint"] = json!(true);
        }
        ToolCategory::Network => {
            annotations["readOnlyHint"] = json!(false);
            annotations["openWorldHint"] = json!(true);
        }
    }
    let mut tool = json!({
        "name": descriptor.name,
        "description": descriptor.description,
        "inputSchema": descriptor.input_schema,
        "annotations": annotations,
    });
    // An object schema is what the protocol asks for. A tool that declares
    // none takes no arguments.
    if !descriptor.input_schema.is_object() {
        tool["inputSchema"] = json!({"type": "object"});
    }
    tool
}

fn call_result(output: rb_tools::ToolOutput) -> CallToolResponse {
    use base64::Engine as _;
    let mut content = vec![json!({"type": "text", "text": output.text})];
    content.extend(output.images.iter().map(|image| {
        json!({
            "type": "image",
            "data": base64::engine::general_purpose::STANDARD.encode(&image.data),
            "mimeType": image.media_type,
        })
    }));
    let result: CallToolResult = serde_json::from_value(json!({
        "content": content,
        "isError": output.is_error,
    }))
    .expect("a call result");
    result.into()
}

/// The transcript's tool use id a request names in its `_meta`.
fn tool_use_id(context: &RequestContext<RoleServer>) -> Option<String> {
    TOOL_USE_ID_KEYS.iter().find_map(|key| {
        context
            .meta
            .get(*key)
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .map(str::to_string)
    })
}

/// Where a call's progress goes: a notification on the client's token, each
/// with a larger count than the last. Without a token the client wants none.
fn progress_sink(context: &RequestContext<RoleServer>) -> Option<ProgressSink> {
    let token = context.meta.get_progress_token()?;
    let peer = context.peer.clone();
    let count = Arc::new(AtomicU64::new(0));
    Some(Arc::new(move |message: String| {
        let step = count.fetch_add(1, Ordering::SeqCst) + 1;
        let peer = peer.clone();
        let param =
            ProgressNotificationParam::new(token.clone(), step as f64).with_message(message);
        tokio::spawn(async move {
            let _ = peer.notify_progress(param).await;
        });
    }))
}

impl ServerHandler for ToolServer {
    fn get_info(&self) -> ServerConfig {
        let capabilities = ServerCapabilities::builder().enable_tools();
        // `listChanged` is a promise to notify, so only a host that signals
        // a change makes it.
        let capabilities = if self.host.tools_changed(&self.binding).is_some() {
            capabilities.enable_tool_list_changed().build()
        } else {
            capabilities.build()
        };
        ServerConfig::new(capabilities).with_server_info(Implementation::new(
            "rustbucket",
            env!("CARGO_PKG_VERSION").to_string(),
        ))
    }

    /// The legacy era notifies on the connection once the client is ready.
    /// The modern one has no such state: its clients ask in
    /// `subscriptions/listen`, which [`ServerHandler::listen`] serves.
    async fn on_initialized(&self, context: NotificationContext<RoleServer>) {
        let Some(mut changes) = self.host.tools_changed(&self.binding) else {
            return;
        };
        let closed = self.closed.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    () = closed.cancelled() => break,
                    changed = changes.changed() => {
                        if changed.is_err() || context.peer.notify_tool_list_changed().await.is_err() {
                            break;
                        }
                    }
                }
            }
        });
    }

    fn accepted_subscription_filter(
        &self,
        requested: &SubscriptionFilter,
    ) -> Option<SubscriptionFilter> {
        self.host.tools_changed(&self.binding)?;
        let mut accepted = SubscriptionFilter::builder();
        if requested.tools_list_changed == Some(true) {
            accepted = accepted.tools_list_changed();
        }
        Some(accepted.build())
    }

    async fn listen(&self, context: SubscriptionContext) -> Result<(), ErrorData> {
        let Some(mut changes) = self.host.tools_changed(&self.binding) else {
            context.cancelled().await;
            return Ok(());
        };
        loop {
            tokio::select! {
                () = context.cancelled() => return Ok(()),
                () = self.closed.cancelled() => return Ok(()),
                changed = changes.changed() => {
                    if changed.is_err() {
                        context.cancelled().await;
                        return Ok(());
                    }
                    let note = ServerNotification::ToolListChangedNotification(
                        ToolListChangedNotification::default(),
                    );
                    if context.sink().send(note).await.is_err() {
                        return Ok(());
                    }
                }
            }
        }
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let tools = self
            .host
            .list_tools(&self.binding)
            .await
            .map_err(|e| protocol_error(ErrorCode::INTERNAL_ERROR, e))?;
        let tools: Vec<Value> = tools.iter().map(mcp_tool).collect();
        serde_json::from_value(json!({ "tools": tools }))
            .map_err(|e| protocol_error(ErrorCode::INTERNAL_ERROR, e.to_string()))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let arguments = Value::Object(request.arguments.clone().unwrap_or_default());
        let cancel = self.closed.child_token();
        // The client's own cancel ends the call too.
        let _linked = {
            let cancel = cancel.clone();
            let client = context.ct.clone();
            EndsWithCall(tokio::spawn(async move {
                client.cancelled().await;
                cancel.cancel();
            }))
        };
        let sink = progress_sink(&context);
        let progress: ProgressSink = match &sink {
            Some(sink) => sink.clone(),
            None => Arc::new(|_| {}),
        };
        // A call that waits on a person says nothing for as long as it
        // takes, and the client times a silent call out.
        let _beat = sink.map(|sink| {
            let every = self.options.heartbeat;
            EndsWithCall(tokio::spawn(async move {
                let mut ticker = tokio::time::interval(every);
                ticker.tick().await;
                loop {
                    ticker.tick().await;
                    sink("still running".to_string());
                }
            }))
        });
        let ctx = CallCtx {
            tool_use_id: tool_use_id(&context),
            cancel,
            progress,
        };
        let outcome = self
            .host
            .call_tool(&self.binding, request.name.as_ref(), arguments, ctx)
            .await;
        match outcome {
            Ok(output) => Ok(call_result(output)),
            Err(CallFailure::UnknownTool) => Err(protocol_error(
                ErrorCode::INVALID_PARAMS,
                format!("unknown tool: {}", request.name),
            )),
            Err(CallFailure::BadArguments(why)) => {
                Err(protocol_error(ErrorCode::INVALID_PARAMS, why))
            }
            Err(CallFailure::Failed(why)) => Err(protocol_error(
                ErrorCode::INTERNAL_ERROR,
                format!("{FAILED_PREFIX}: {why}"),
            )),
        }
    }
}
