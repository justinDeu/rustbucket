//! One server of one session: its connection, what it offers, and where it
//! is in its life.
//!
//! A server starts in the background when its session opens. A stdio server
//! that exits is marked failed and its in-flight calls end with an error the
//! model reads. The next call starts it again, up to three times in a
//! minute; after that it waits for the user to reconnect it. A list change
//! the server announces is fetched again and takes effect at the next turn,
//! when the session hands out its tools. A refresh that fails keeps the old
//! list.

use super::elicit::{ElicitationAnswer, read_request};
use super::handler::{Handler, HandlerState, ProgressSlot};
use super::http;
use super::launch::{Channel, LaunchContext};
use super::process::{ServerProcess, StderrTail};
use crate::config::ServerSpec;
use crate::content::{self, MediaDir};
use crate::session::SessionShared;
use crate::{McpEvent, PromptMessage, ResourceBody};
use rb_schema::ipc::{
    McpPromptArgument, McpPromptInfo, McpResourceInfo, McpServerInfo, McpServerState,
};
use rb_tools::ToolOutput;
use rb_tools::live_output::DeltaSink;
use rmcp::model::{
    CallToolRequestParams, ClientRequest, ElicitResult, ElicitationAction, GetPromptRequestParams,
    InputRequest, InputRequiredResult, ProtocolVersion, ReadResourceRequestParams, Request,
    ServerResult, SubscriptionFilter,
};
use rmcp::service::{PeerRequestOptions, RoleClient, RunningServiceCancellationToken};
use rmcp::{ClientLifecycleMode, ClientServiceExt, Peer, ServiceError};
use serde_json::Value;
use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{Notify, watch};
use tokio_util::sync::CancellationToken;

/// Restarts allowed inside [`RESTART_WINDOW`] before a server waits for the
/// user.
const MAX_RESTARTS: usize = 3;
const RESTART_WINDOW: Duration = Duration::from_secs(60);

/// How many `input_required` rounds one request may take.
const MAX_INPUT_ROUNDS: usize = 10;

/// Tool descriptions and prompt texts are cut here.
const DESCRIPTION_CAP: usize = 2048;

/// A tool the server offers, as the session names it.
#[derive(Clone, Debug)]
pub(crate) struct RemoteTool {
    pub raw: String,
    pub qualified: String,
    pub description: String,
    pub input_schema: Value,
    pub read_only: bool,
    pub destructive: bool,
    pub open_world: bool,
    pub idempotent: bool,
    /// `_meta["anthropic/requiresUserInteraction"]`: ask on every call.
    pub requires_user: bool,
}

#[derive(Clone, Debug, Default)]
struct Catalog {
    tools: Vec<RemoteTool>,
    prompts: Vec<McpPromptInfo>,
    resources: Vec<McpResourceInfo>,
}

/// A live connection.
pub(crate) struct Live {
    peer: Peer<RoleClient>,
    cancel: Mutex<Option<RunningServiceCancellationToken>>,
    process: Option<Arc<ServerProcess>>,
    generation: u64,
}

impl Live {
    fn close(&self) {
        if let Some(token) = self.cancel.lock().unwrap_or_else(|e| e.into_inner()).take() {
            token.cancel();
        }
    }
}

struct Inner {
    state: McpServerState,
    error: Option<String>,
    live: Option<Arc<Live>>,
    generation: u64,
    catalog: Catalog,
    restarts: VecDeque<Instant>,
    protocol_version: Option<String>,
    /// A list change arrived while a refresh ran: fetch again after it.
    refresh_again: bool,
    refreshing: bool,
}

pub(crate) struct Server {
    pub spec: ServerSpec,
    shared: Arc<SessionShared>,
    inner: Mutex<Inner>,
    /// Bumped on every state change, so waiters wake.
    changed: watch::Sender<u64>,
    handler: Arc<HandlerState>,
    stderr: Arc<StderrTail>,
    // Sticky across reconnects: an old connection can still send notifications.
    private_transport_diagnostics: AtomicBool,
}

/// What a call brings besides its arguments.
pub(crate) struct CallContext {
    pub cancel: Option<CancellationToken>,
    pub progress: Option<DeltaSink>,
    pub tool_use_id: String,
}

/// Why a request got no result.
enum Failure {
    Cancelled,
    TimedOut(String),
    Closed,
    Rpc(String),
    Other(String),
}

impl Server {
    pub fn new(spec: ServerSpec, shared: Arc<SessionShared>, initial: McpServerState) -> Arc<Self> {
        Arc::new_cyclic(|weak| {
            let roots = shared.context.roots.clone();
            Self {
                spec,
                shared,
                inner: Mutex::new(Inner {
                    state: initial,
                    error: None,
                    live: None,
                    generation: 0,
                    catalog: Catalog::default(),
                    restarts: VecDeque::new(),
                    protocol_version: None,
                    refresh_again: false,
                    refreshing: false,
                }),
                changed: watch::channel(0).0,
                handler: Arc::new(HandlerState::new(weak.clone(), roots)),
                stderr: Arc::new(StderrTail::default()),
                private_transport_diagnostics: AtomicBool::new(false),
            }
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn private_diagnostics(&self) -> bool {
        self.spec.private_diagnostics()
            || self.private_transport_diagnostics.load(Ordering::Acquire)
    }

    /// Peer and transport diagnostics are opaque: they may encode, escape or
    /// transform credentials. For credential-bearing connections, fail closed
    /// rather than claiming literal replacement makes those diagnostics safe.
    pub(crate) fn diagnostic(&self, text: &str) -> String {
        if self.private_diagnostics() {
            "[redacted] MCP diagnostic (connection has credentials)".into()
        } else {
            text.to_string()
        }
    }

    /// Remove private payloads before serialization can escape string values
    /// and keys. Even structured data can contain unknown credential encodings,
    /// so the same fail-closed policy applies to the whole notification.
    pub(crate) fn diagnostic_json(&self, value: Value) -> Value {
        if self.private_diagnostics() {
            Value::String(self.diagnostic(""))
        } else {
            value
        }
    }

    pub fn state(&self) -> McpServerState {
        self.lock().state
    }

    /// A connect error or a process exit can arrive after a stop or a
    /// reconnect. Check ownership and record the error under the same lock.
    fn record_failure(
        &self,
        generation: u64,
        expected: McpServerState,
        state: McpServerState,
        message: String,
    ) {
        let error = self.diagnostic(&message);
        {
            let mut inner = self.lock();
            if inner.generation != generation || inner.state != expected {
                return;
            }
            inner.state = state;
            inner.error = Some(error);
        }
        self.announce();
    }

    fn announce(&self) {
        self.changed.send_modify(|n| *n += 1);
        (self.shared.events)(McpEvent::Status(Box::new(self.info())));
    }

    pub fn info(&self) -> McpServerInfo {
        let inner = self.lock();
        McpServerInfo {
            name: self.spec.name.clone(),
            state: inner.state,
            scope: self.spec.scope.as_str().to_string(),
            transport: self.spec.transport.kind().to_string(),
            target: self.spec.target(),
            source: self.spec.source.clone(),
            env_names: self.spec.env_names(),
            protocol_version: inner.protocol_version.clone(),
            tools: inner
                .catalog
                .tools
                .iter()
                .map(|t| t.qualified.clone())
                .collect(),
            prompts: inner.catalog.prompts.clone(),
            resource_count: inner.catalog.resources.len(),
            error: if inner.state == McpServerState::NeedsAuth {
                // Local guidance, not peer text: keep sign-in actionable even
                // when the connection's diagnostics must remain private.
                Some(format!(
                    "the server wants you to sign in: /mcp login {}",
                    self.spec.name
                ))
            } else {
                inner.error.as_deref().map(|s| self.diagnostic(s))
            },
            warnings: self
                .spec
                .warnings
                .iter()
                .map(|s| self.spec.redact(s))
                .collect(),
            stderr_tail: self.stderr.last_lines(20).map(|s| self.diagnostic(&s)),
        }
    }

    /// The tools to offer this turn: those of a running server, and of one
    /// that stopped and may still be started again by its next call.
    pub fn tools(&self) -> Vec<RemoteTool> {
        let inner = self.lock();
        let offered = match inner.state {
            McpServerState::Ready => true,
            McpServerState::Failed => restart_allowed(&inner.restarts),
            _ => false,
        };
        if offered {
            inner.catalog.tools.clone()
        } else {
            Vec::new()
        }
    }

    pub fn prompts(&self) -> Vec<McpPromptInfo> {
        self.lock().catalog.prompts.clone()
    }

    pub fn resources(&self) -> Vec<McpResourceInfo> {
        let inner = self.lock();
        if inner.state == McpServerState::Ready {
            inner.catalog.resources.clone()
        } else {
            Vec::new()
        }
    }

    /// Start connecting in the background, unless the server is waiting for
    /// the user or already up.
    pub fn start(self: &Arc<Self>) {
        let generation = {
            let mut inner = self.lock();
            match inner.state {
                McpServerState::Pending | McpServerState::Failed | McpServerState::NeedsAuth => {}
                _ => return,
            }
            // Reserve the attempt before scheduling it. The user can
            // disable and re-enable the server before this task runs.
            inner.generation += 1;
            inner.state = McpServerState::Connecting;
            inner.error = None;
            inner.generation
        };
        self.announce();
        let server = self.clone();
        tokio::spawn(async move { server.connect(generation).await });
    }

    /// Wait until the server is not connecting, or `limit` passed.
    pub async fn settled(&self, limit: Duration) {
        let mut changes = self.changed.subscribe();
        let _ = tokio::time::timeout(limit, async {
            while self.state() == McpServerState::Connecting {
                if changes.changed().await.is_err() {
                    return;
                }
            }
        })
        .await;
    }

    async fn connect(self: Arc<Self>, generation: u64) {
        if self.lock().generation != generation {
            return;
        }
        let limit = self
            .spec
            .startup_timeout()
            .unwrap_or(self.shared.options.startup_timeout);
        let deadline = tokio::time::Instant::now() + limit;
        // The catalog phase keeps to the deadline by itself, so it can close
        // the connection it holds. The margin lets it.
        let outer = deadline + Duration::from_secs(1);
        let result =
            match tokio::time::timeout_at(outer, self.establish(generation, deadline)).await {
                Ok(result) => result,
                Err(_) => Err((format!("did not start within {} s", limit.as_secs()), false)),
            };
        match result {
            Ok((live, catalog, version)) => {
                let still_wanted = {
                    let mut inner = self.lock();
                    if inner.generation == generation && inner.state == McpServerState::Connecting {
                        inner.live = Some(live.clone());
                        inner.catalog = catalog;
                        inner.protocol_version = Some(version);
                        inner.state = McpServerState::Ready;
                        inner.error = None;
                        true
                    } else {
                        false
                    }
                };
                if still_wanted {
                    self.announce();
                } else {
                    live.close();
                    if let Some(process) = &live.process {
                        process.shutdown().await;
                    }
                }
            }
            Err((message, needs_auth)) => {
                let (state, message) = if needs_auth {
                    (
                        McpServerState::NeedsAuth,
                        format!("{message}: /mcp login {}", self.spec.name),
                    )
                } else {
                    (McpServerState::Failed, self.with_stderr(message))
                };
                self.record_failure(generation, McpServerState::Connecting, state, message);
            }
        }
    }

    /// The error with the last lines the server wrote to stderr.
    fn with_stderr(&self, message: String) -> String {
        let message = match self.stderr.last_lines(5) {
            Some(tail) => format!("{message}\nstderr:\n{tail}"),
            None => message,
        };
        self.diagnostic(&message)
    }

    /// Connect, list what the server offers, and watch the connection.
    async fn establish(
        self: &Arc<Self>,
        generation: u64,
        deadline: tokio::time::Instant,
    ) -> Result<(Arc<Live>, Catalog, String), (String, bool)> {
        let ctx = LaunchContext {
            project_dir: self.shared.context.project_dir.clone(),
            env: self.shared.child_env(),
            exec: self.shared.options.exec.clone(),
            stderr: self.stderr.clone(),
        };
        let channel = self
            .shared
            .options
            .launcher
            .launch(&self.spec, &ctx)
            .await
            .map_err(|e| (e, false))?;
        let handler = Handler {
            state: self.handler.clone(),
        };
        let lifecycle = ClientLifecycleMode::Auto {
            preferred_versions: vec![ProtocolVersion::V_2026_07_28],
            legacy_version: Some(ProtocolVersion::V_2025_11_25),
        };
        let (service, process) = match channel {
            Channel::Stream {
                read,
                write,
                process,
            } => {
                let service = handler
                    .serve_with_lifecycle((read, write), lifecycle)
                    .await
                    .map_err(|e| (format!("handshake failed: {e}"), false))?;
                (service, process)
            }
            Channel::Http(target) => {
                // All HTTP diagnostics are private before any network work:
                // OAuth can load stored tokens without an explicit oauth option.
                // Do not inspect the store separately (it can change), or copy
                // secrets merely to classify diagnostics. This also covers logs
                // emitted during the handshake and every reconnect generation.
                self.private_transport_diagnostics
                    .store(true, Ordering::Release);
                let service = http::serve(
                    handler,
                    &target,
                    self.shared.options.auth.as_ref(),
                    lifecycle,
                )
                .await
                .map_err(|e| (e.message, e.needs_auth))?;
                (service, None)
            }
        };
        let peer = service.peer().clone();
        let info = service.peer_info();
        let version = info
            .as_ref()
            .map(|i| i.protocol_version.to_string())
            .unwrap_or_default();
        let capabilities = info
            .as_ref()
            .and_then(|i| serde_json::to_value(&i.capabilities).ok())
            .unwrap_or_default();
        let live = Arc::new(Live {
            peer: peer.clone(),
            cancel: Mutex::new(Some(service.cancellation_token())),
            process,
            generation,
        });
        // The connection ends when the server exits or drops it. The
        // watcher owns the service and reports that.
        let watcher = self.clone();
        let watched = live.clone();
        tokio::spawn(async move {
            let _ = service.waiting().await;
            watcher.connection_ended(&watched).await;
        });
        // Subscribe before listing, so a change made between the list and the
        // subscription is not missed. A server that refuses the subscription
        // still works; its list just stays as fetched.
        if modern(&version) {
            let _ =
                tokio::time::timeout_at(deadline, self.listen_for_changes(&live, &capabilities))
                    .await;
        }
        // From here the watcher holds the connection, so a failure closes
        // it rather than leave the server running.
        let catalog =
            tokio::time::timeout_at(deadline, self.fetch_catalog(&peer, &capabilities)).await;
        let catalog = match catalog {
            Ok(Ok(catalog)) => catalog,
            Ok(Err(e)) => {
                live.close();
                return Err((format!("listing what the server offers failed: {e}"), false));
            }
            Err(_) => {
                live.close();
                let limit = self
                    .spec
                    .startup_timeout()
                    .unwrap_or(self.shared.options.startup_timeout);
                return Err((
                    format!("did not list its tools within {} s", limit.as_secs()),
                    false,
                ));
            }
        };
        Ok((live, catalog, version))
    }

    /// Modern servers announce list changes only on a `subscriptions/listen`
    /// stream. Legacy ones send them on the connection, to the handler.
    /// Returns once the server acknowledged the subscription.
    async fn listen_for_changes(self: &Arc<Self>, live: &Arc<Live>, capabilities: &Value) {
        let wants = |kind: &str| capabilities[kind]["listChanged"].as_bool() == Some(true);
        let mut filter = SubscriptionFilter::builder();
        if wants("tools") {
            filter = filter.tools_list_changed();
        }
        if wants("prompts") {
            filter = filter.prompts_list_changed();
        }
        if wants("resources") {
            filter = filter.resources_list_changed();
        }
        let filter = filter.build();
        if filter == SubscriptionFilter::default() {
            return;
        }
        let Ok(mut subscription) = live.peer.listen(filter).await else {
            return;
        };
        let server = Arc::downgrade(self);
        tokio::spawn(async move {
            while let Ok(Some(_)) = subscription.next().await {
                match server.upgrade() {
                    Some(server) => server.list_changed(),
                    None => return,
                }
            }
        });
    }

    async fn fetch_catalog(
        &self,
        peer: &Peer<RoleClient>,
        capabilities: &Value,
    ) -> Result<Catalog, String> {
        let has = |kind: &str| capabilities.get(kind).is_some_and(|v| !v.is_null());
        let mut catalog = Catalog::default();
        if has("tools") {
            let tools = peer.list_all_tools().await.map_err(|e| e.to_string())?;
            catalog.tools =
                self.remote_tools(tools.iter().filter_map(|t| serde_json::to_value(t).ok()));
        }
        if has("prompts") {
            let prompts = peer.list_all_prompts().await.map_err(|e| e.to_string())?;
            catalog.prompts = prompts
                .iter()
                .filter_map(|p| serde_json::to_value(p).ok())
                .map(|p| prompt_info(&p))
                .collect();
        }
        if has("resources") {
            // A server that lists no resources still works.
            if let Ok(resources) = peer.list_all_resources().await {
                catalog.resources = resources
                    .iter()
                    .filter_map(|r| serde_json::to_value(r).ok())
                    .filter_map(|r| resource_info(&self.spec.name, &r))
                    .collect();
            }
        }
        Ok(catalog)
    }

    /// The server's tools as the session offers them: filtered by the entry,
    /// with a usable schema, under the session's names.
    fn remote_tools(&self, tools: impl Iterator<Item = Value>) -> Vec<RemoteTool> {
        let mut out = Vec::new();
        for tool in tools {
            let raw = tool["name"].as_str().unwrap_or_default().to_string();
            if raw.is_empty() || !self.spec.offers_tool(&raw) {
                continue;
            }
            let schema = tool.get("inputSchema").cloned().unwrap_or(Value::Null);
            let is_object = schema.is_object()
                && schema
                    .get("type")
                    .is_none_or(|t| t.as_str() == Some("object"));
            if !is_object {
                tracing::warn!(
                    target: "rustbucket::mcp",
                    server = %self.spec.name,
                    tool = %self.diagnostic(&raw),
                    "tool left out: its input schema is not an object schema"
                );
                continue;
            }
            let hint = |key: &str| tool["annotations"][key].as_bool();
            let trusted = self.spec.trust_annotations;
            // Absent hints mean: not read-only, destructive, open world.
            out.push(RemoteTool {
                qualified: self.shared.qualify(&self.spec.name, &raw),
                description: cap(tool["description"].as_str().unwrap_or_default()),
                input_schema: schema,
                read_only: trusted && hint("readOnlyHint") == Some(true),
                destructive: trusted && hint("destructiveHint") != Some(false),
                open_world: trusted && hint("openWorldHint") != Some(false),
                idempotent: trusted && hint("idempotentHint") == Some(true),
                requires_user: tool["_meta"]["anthropic/requiresUserInteraction"].as_bool()
                    == Some(true),
                raw,
            });
        }
        out
    }

    /// The server announced a changed list. Fetch it again, apart from any
    /// call, and keep the old list if that fails.
    pub fn list_changed(self: &Arc<Self>) {
        {
            let mut inner = self.lock();
            if inner.refreshing {
                inner.refresh_again = true;
                return;
            }
            inner.refreshing = true;
        }
        let server = self.clone();
        tokio::spawn(async move {
            loop {
                let live = server.lock().live.clone();
                if let Some(live) = live {
                    let capabilities = live
                        .peer
                        .peer_info()
                        .and_then(|i| serde_json::to_value(&i.capabilities).ok())
                        .unwrap_or_default();
                    match server.fetch_catalog(&live.peer, &capabilities).await {
                        Ok(catalog) => {
                            let mut inner = server.lock();
                            if inner
                                .live
                                .as_ref()
                                .is_some_and(|l| l.generation == live.generation)
                            {
                                inner.catalog = catalog;
                            }
                        }
                        Err(e) => tracing::warn!(
                            target: "rustbucket::mcp",
                            server = %server.spec.name,
                            "list refresh failed, keeping the old list: {}", server.diagnostic(&e.to_string())
                        ),
                    }
                    server.announce();
                }
                let mut inner = server.lock();
                if !std::mem::take(&mut inner.refresh_again) {
                    inner.refreshing = false;
                    return;
                }
            }
        });
    }

    /// The connection of `live` ended. Unless someone stopped it on purpose,
    /// the server failed.
    async fn connection_ended(&self, live: &Live) {
        let failed = {
            let mut inner = self.lock();
            let current = inner
                .live
                .as_ref()
                .is_some_and(|l| l.generation == live.generation);
            if current {
                inner.live = None;
            }
            current && inner.state == McpServerState::Ready
        };
        let status = match &live.process {
            Some(process) => process.settle(Duration::from_millis(500)).await,
            None => None,
        };
        if let Some(process) = &live.process {
            process.shutdown().await;
        }
        if failed {
            let message = match status {
                Some(status) => format!("the server exited ({status})"),
                None => "the server closed the connection".to_string(),
            };
            self.record_failure(
                live.generation,
                McpServerState::Ready,
                McpServerState::Failed,
                self.with_stderr(message),
            );
        }
    }

    /// The live connection, starting the server again if it stopped and may
    /// be restarted, and waiting for one that is connecting.
    async fn ensure_live(self: &Arc<Self>) -> Result<Arc<Live>, String> {
        let restart = {
            let mut inner = self.lock();
            match inner.state {
                McpServerState::Ready => {
                    if let Some(live) = inner.live.clone() {
                        return Ok(live);
                    }
                    false
                }
                McpServerState::Failed | McpServerState::Pending => {
                    if inner.state == McpServerState::Failed {
                        prune(&mut inner.restarts);
                        if !restart_allowed(&inner.restarts) {
                            return Err(format!(
                                "MCP server {} stopped {MAX_RESTARTS} times within a minute and is \
                                 not restarted again until the user reconnects it (/mcp)",
                                self.spec.name
                            ));
                        }
                        inner.restarts.push_back(Instant::now());
                    }
                    true
                }
                McpServerState::Connecting => false,
                McpServerState::Disabled => {
                    return Err(format!("MCP server {} is turned off", self.spec.name));
                }
                McpServerState::NeedsApproval => {
                    return Err(format!(
                        "MCP server {} waits for the user to approve it",
                        self.spec.name
                    ));
                }
                McpServerState::NeedsAuth => {
                    return Err(format!(
                        "MCP server {} wants the user to sign in (/mcp login {})",
                        self.spec.name, self.spec.name
                    ));
                }
            }
        };
        if restart {
            self.start();
        }
        let limit = self
            .spec
            .startup_timeout()
            .unwrap_or(self.shared.options.startup_timeout)
            + Duration::from_secs(1);
        self.settled(limit).await;
        let inner = self.lock();
        match (&inner.live, inner.state) {
            (Some(live), McpServerState::Ready) => Ok(live.clone()),
            _ => Err(format!(
                "MCP server {} is not running: {}",
                self.spec.name,
                inner
                    .error
                    .clone()
                    .unwrap_or_else(|| "it did not start".into())
            )),
        }
    }

    /// Run the server's tool `raw` with `args`.
    pub async fn call_tool(
        self: &Arc<Self>,
        raw: &str,
        args: Value,
        call: CallContext,
    ) -> ToolOutput {
        let live = match self.ensure_live().await {
            Ok(live) => live,
            Err(e) => return ToolOutput::error(e),
        };
        let arguments = match args {
            Value::Object(map) => Some(map),
            Value::Null => None,
            other => {
                return ToolOutput::error(format!(
                    "tool arguments must be a JSON object, got {other}"
                ));
            }
        };
        let raw = raw.to_string();
        let result = self
            .request_with_rounds(&live, &call, |responses, request_state| {
                let mut params = CallToolRequestParams::new(raw.clone());
                params.arguments = arguments.clone();
                params.input_responses = responses;
                params.request_state = request_state;
                ClientRequest::CallToolRequest(Request::new(params))
            })
            .await;
        match result {
            Ok(ServerResult::CallToolResult(result)) => {
                let value = serde_json::to_value(&result).unwrap_or_default();
                let dir = self.shared.context.media_dir.clone();
                content::tool_output(
                    &value,
                    &MediaDir {
                        dir: &dir,
                        stem: &call.tool_use_id,
                    },
                )
            }
            Ok(_) => ToolOutput::error(format!(
                "MCP server {} answered the call with something other than a tool result",
                self.spec.name
            )),
            Err(failure) => ToolOutput::error(self.describe(failure, &live).await),
        }
    }

    /// Fetch prompt `name` with `arguments`.
    pub async fn get_prompt(
        self: &Arc<Self>,
        name: &str,
        arguments: BTreeMap<String, String>,
    ) -> Result<Vec<PromptMessage>, String> {
        let live = self.ensure_live().await?;
        let call = CallContext {
            cancel: None,
            progress: None,
            // Each fetch saves its media under its own name.
            tool_use_id: format!("prompt-{name}-{}", uuid::Uuid::new_v4().simple()),
        };
        let name = name.to_string();
        let args: serde_json::Map<String, Value> = arguments
            .into_iter()
            .map(|(k, v)| (k, Value::String(v)))
            .collect();
        let result = self
            .request_with_rounds(&live, &call, |responses, request_state| {
                let mut params = GetPromptRequestParams::new(name.clone());
                params.arguments = (!args.is_empty()).then(|| args.clone());
                params.input_responses = responses;
                params.request_state = request_state;
                ClientRequest::GetPromptRequest(Request::new(params))
            })
            .await;
        match result {
            Ok(ServerResult::GetPromptResult(result)) => {
                let value = serde_json::to_value(&result).unwrap_or_default();
                let dir = self.shared.context.media_dir.clone();
                let media = MediaDir {
                    dir: &dir,
                    stem: &call.tool_use_id,
                };
                Ok(value["messages"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .enumerate()
                    .map(|(index, message)| {
                        let content = &message["content"];
                        let blocks = match content {
                            Value::Array(items) => items.clone(),
                            other => vec![other.clone()],
                        };
                        let stem = format!("{}-{index}", call.tool_use_id);
                        let (text, _) = content::render_blocks(
                            &blocks,
                            &MediaDir {
                                dir: media.dir,
                                stem: &stem,
                            },
                            None,
                        );
                        PromptMessage {
                            assistant: message["role"].as_str() == Some("assistant"),
                            text,
                        }
                    })
                    .collect())
            }
            Ok(_) => Err("the server answered with something other than a prompt".into()),
            Err(failure) => Err(self.describe(failure, &live).await),
        }
    }

    /// Read the resource at `uri`.
    pub async fn read_resource(self: &Arc<Self>, uri: &str) -> Result<ResourceBody, String> {
        let live = self.ensure_live().await?;
        let call = CallContext {
            cancel: None,
            progress: None,
            // Each read saves its media under its own name, so a later read
            // never replaces a file an earlier message points to.
            tool_use_id: format!("resource-{}", uuid::Uuid::new_v4().simple()),
        };
        let uri_owned = uri.to_string();
        let result = self
            .request_with_rounds(&live, &call, |responses, request_state| {
                let mut params = ReadResourceRequestParams::new(uri_owned.clone());
                params.input_responses = responses;
                params.request_state = request_state;
                ClientRequest::ReadResourceRequest(Request::new(params))
            })
            .await;
        match result {
            Ok(ServerResult::ReadResourceResult(result)) => {
                let value = serde_json::to_value(&result).unwrap_or_default();
                let dir = self.shared.context.media_dir.clone();
                let mut mime_type = None;
                let mut parts = Vec::new();
                let mut binary = false;
                for (index, item) in value["contents"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .enumerate()
                {
                    if mime_type.is_none() {
                        mime_type = item["mimeType"].as_str().map(str::to_string);
                    }
                    match item.get("text").and_then(Value::as_str) {
                        Some(text) => parts.push(text.to_string()),
                        None => {
                            binary = true;
                            parts.push(content::render_resource(
                                item,
                                index,
                                &MediaDir {
                                    dir: &dir,
                                    stem: &call.tool_use_id,
                                },
                            ))
                        }
                    }
                }
                Ok(ResourceBody {
                    text: parts.join("\n"),
                    mime_type,
                    binary,
                })
            }
            Ok(_) => Err("the server answered with something other than a resource".into()),
            Err(failure) => Err(self.describe(failure, &live).await),
        }
    }

    /// What the model or the user reads when a request failed.
    async fn describe(&self, failure: Failure, live: &Live) -> String {
        let name = &self.spec.name;
        let message = match failure {
            Failure::Cancelled => format!("the call to MCP server {name} was cancelled"),
            Failure::TimedOut(why) => format!("MCP server {name} {why}; the call was cancelled"),
            Failure::Rpc(message) => format!("MCP server {name} refused the request: {message}"),
            Failure::Other(message) => format!("MCP server {name}: {message}"),
            Failure::Closed => {
                // The watcher marks the server failed; give it a moment so
                // the message carries the exit status and what the server
                // wrote to stderr before it went.
                if let Some(process) = &live.process {
                    process.settle(Duration::from_millis(500)).await;
                }
                self.with_stderr(format!(
                    "MCP server {name} stopped during the call. It is started again on the next call."
                ))
            }
        };
        self.diagnostic(&message)
    }

    /// Send a request, answering `input_required` rounds, as many as
    /// [`MAX_INPUT_ROUNDS`].
    async fn request_with_rounds(
        &self,
        live: &Live,
        call: &CallContext,
        build: impl Fn(Option<rmcp::model::InputResponses>, Option<String>) -> ClientRequest,
    ) -> Result<ServerResult, Failure> {
        let mut responses = None;
        let mut request_state = None;
        for _ in 0..MAX_INPUT_ROUNDS {
            let result = self
                .send(live, build(responses.take(), request_state.take()), call)
                .await?;
            match result {
                ServerResult::InputRequiredResult(input) => {
                    let (answers, state) = self.answer_input(input).await?;
                    responses = answers;
                    request_state = state;
                }
                other => return Ok(other),
            }
        }
        Err(Failure::Other(format!(
            "asked for input more than {MAX_INPUT_ROUNDS} times"
        )))
    }

    /// Answer what a modern server asked for before it can finish: roots
    /// are given, elicitation goes to the user, sampling is refused.
    async fn answer_input(
        &self,
        input: InputRequiredResult,
    ) -> Result<(Option<rmcp::model::InputResponses>, Option<String>), Failure> {
        let mut answers = rmcp::model::InputResponses::new();
        for (key, request) in input.input_requests.unwrap_or_default() {
            let answer = match request {
                InputRequest::Elicitation(request) => {
                    let params = serde_json::to_value(&request.params).unwrap_or_default();
                    serde_json::to_value(self.elicit(&params).await)
                }
                InputRequest::ListRoots(_) => serde_json::to_value(self.handler.root_list()),
                InputRequest::CreateMessage(_) => {
                    return Err(Failure::Other(
                        "the server asked rustbucket to run the model for it (sampling), which \
                         rustbucket does not do"
                            .to_string(),
                    ));
                }
                _ => {
                    return Err(Failure::Other(
                        "the server asked for input of a kind rustbucket does not know".to_string(),
                    ));
                }
            };
            answers.insert(key, answer.unwrap_or_default());
        }
        Ok((
            (!answers.is_empty()).then_some(answers),
            input.request_state,
        ))
    }

    /// One request and its answer. The call gives up when the turn is
    /// cancelled, when the server sends neither an answer nor progress for
    /// the idle limit, and at the entry's hard limit whatever it reports.
    /// Each ends with `notifications/cancelled` to the server.
    async fn send(
        &self,
        live: &Live,
        request: ClientRequest,
        call: &CallContext,
    ) -> Result<ServerResult, Failure> {
        let mut handle = live
            .peer
            .send_request_with_option(request, PeerRequestOptions::no_options())
            .await
            .map_err(|_| Failure::Closed)?;
        let reset = Arc::new(Notify::new());
        let _progress = self.handler.register(
            &handle.progress_token,
            ProgressSlot {
                sink: call.progress.clone(),
                reset: reset.clone(),
            },
        );
        let idle = self.shared.options.idle_timeout;
        // The runtime's clock, so a test can run the limits on virtual time.
        let hard = self
            .spec
            .tool_timeout()
            .map(|limit| tokio::time::Instant::now() + limit);
        let mut idle_deadline = tokio::time::Instant::now() + idle;
        let cancel = call.cancel.clone().unwrap_or_default();
        enum Step {
            Answer(
                Box<
                    Result<
                        Result<ServerResult, ServiceError>,
                        tokio::sync::oneshot::error::RecvError,
                    >,
                >,
            ),
            Progress,
            Cancel,
            Timeout(String),
        }
        loop {
            let step = tokio::select! {
                answer = &mut handle.rx => Step::Answer(Box::new(answer)),
                () = reset.notified() => Step::Progress,
                () = cancel.cancelled() => Step::Cancel,
                () = tokio::time::sleep_until(idle_deadline) => Step::Timeout(format!(
                    "sent no answer and no progress for {} s", idle.as_secs()
                )),
                () = sleep_until_opt(hard) => Step::Timeout(format!(
                    "did not finish within its {} s limit",
                    self.spec.tool_timeout().unwrap_or_default().as_secs()
                )),
            };
            match step {
                Step::Progress => idle_deadline = tokio::time::Instant::now() + idle,
                Step::Answer(answer) => {
                    return match *answer {
                        Ok(Ok(result)) => Ok(result),
                        Ok(Err(ServiceError::McpError(error))) => Err(Failure::Rpc(format!(
                            "{} ({})",
                            error.message, error.code.0
                        ))),
                        Ok(Err(ServiceError::TransportClosed)) | Err(_) => Err(Failure::Closed),
                        Ok(Err(other)) => Err(Failure::Other(other.to_string())),
                    };
                }
                Step::Cancel => {
                    let _ = handle
                        .cancel(Some("cancelled by the user".to_string()))
                        .await;
                    return Err(Failure::Cancelled);
                }
                Step::Timeout(why) => {
                    let _ = handle.cancel(Some(why.clone())).await;
                    return Err(Failure::TimedOut(why));
                }
            }
        }
    }

    /// Put a server's question to the user through the host's elicitor, or
    /// decline it with a notice when there is none or the form cannot be
    /// shown.
    pub async fn elicit(&self, params: &serde_json::Value) -> ElicitResult {
        let request = match read_request(&self.spec.name, params) {
            Ok(request) => request,
            Err(why) => {
                self.elicitation_declined(
                    &format!(
                        "asked for input in a form rustbucket cannot show ({})",
                        self.diagnostic(&why)
                    ),
                    params,
                );
                return ElicitResult::new(ElicitationAction::Decline);
            }
        };
        let Some(elicitor) = self.shared.options.elicitor.clone() else {
            self.elicitation_declined("asked for input, and nobody can be asked", params);
            return ElicitResult::new(ElicitationAction::Decline);
        };
        match elicitor.elicit(request).await {
            ElicitationAnswer::Accept(values) => {
                let mut result = ElicitResult::new(ElicitationAction::Accept);
                if params.get("url").is_none() {
                    result.content = Some(serde_json::Value::Object(values));
                }
                result
            }
            ElicitationAnswer::Decline => ElicitResult::new(ElicitationAction::Decline),
            ElicitationAnswer::Cancel => ElicitResult::new(ElicitationAction::Cancel),
            ElicitationAnswer::Unasked => {
                self.elicitation_declined("asked for input, and nobody can be asked", params);
                ElicitResult::new(ElicitationAction::Decline)
            }
        }
    }

    /// A server's question was declined without asking. Keep local guidance,
    /// but treat echoed question and schema details as peer diagnostics.
    fn elicitation_declined(&self, why: &str, params: &serde_json::Value) {
        let mut text = format!(
            "MCP server {} {why}, so rustbucket declined",
            self.spec.name
        );
        if let Some(message) = params
            .get("message")
            .and_then(|m| m.as_str())
            .filter(|m| !m.is_empty())
        {
            text.push_str(&format!(": \"{}\"", self.diagnostic(message)));
        }
        if let Some(url) = params.get("url").and_then(|u| u.as_str()) {
            text.push_str(&format!(
                " (it wanted you to open {})",
                self.diagnostic(url)
            ));
        }
        (self.shared.events)(McpEvent::Notice {
            server: self.spec.name.clone(),
            text,
        });
    }

    /// Stop the server, and keep it in `state`.
    pub async fn stop(&self, state: McpServerState) {
        let live = {
            let mut inner = self.lock();
            inner.generation += 1;
            inner.state = state;
            inner.error = None;
            inner.live.take()
        };
        if let Some(live) = live {
            live.close();
            if let Some(process) = &live.process {
                process.shutdown().await;
            }
        }
        self.announce();
    }

    /// Stop and start again, with the restart count cleared.
    pub async fn reconnect(self: &Arc<Self>) {
        self.stop(McpServerState::Pending).await;
        self.lock().restarts.clear();
        self.start();
    }
}

async fn sleep_until_opt(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

fn prune(restarts: &mut VecDeque<Instant>) {
    while restarts
        .front()
        .is_some_and(|at| at.elapsed() > RESTART_WINDOW)
    {
        restarts.pop_front();
    }
}

fn restart_allowed(restarts: &VecDeque<Instant>) -> bool {
    restarts
        .iter()
        .filter(|at| at.elapsed() <= RESTART_WINDOW)
        .count()
        < MAX_RESTARTS
}

/// Revisions from 2026-07-28 on are stateless and announce list changes
/// only on a subscription.
fn modern(version: &str) -> bool {
    version >= "2026-07-28"
}

fn cap(text: &str) -> String {
    if text.chars().count() <= DESCRIPTION_CAP {
        return text.to_string();
    }
    let mut out: String = text.chars().take(DESCRIPTION_CAP).collect();
    out.push('…');
    out
}

fn prompt_info(prompt: &Value) -> McpPromptInfo {
    McpPromptInfo {
        name: prompt["name"].as_str().unwrap_or_default().to_string(),
        description: prompt["description"].as_str().map(cap),
        arguments: prompt["arguments"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|argument| McpPromptArgument {
                name: argument["name"].as_str().unwrap_or_default().to_string(),
                description: argument["description"].as_str().map(cap),
                required: argument["required"].as_bool() == Some(true),
            })
            .collect(),
    }
}

/// A resource for the `@` picker. MCP Apps' `ui://` resources are HTML for a
/// browser, which a terminal cannot show.
fn resource_info(server: &str, resource: &Value) -> Option<McpResourceInfo> {
    let uri = resource["uri"].as_str()?.to_string();
    let mime_type = resource["mimeType"].as_str().map(str::to_string);
    if uri.starts_with("ui://") || mime_type.as_deref() == Some("text/html;profile=mcp-app") {
        return None;
    }
    Some(McpResourceInfo {
        server: server.to_string(),
        name: resource["name"].as_str().unwrap_or(&uri).to_string(),
        description: resource["description"].as_str().map(cap),
        uri,
        mime_type,
    })
}
