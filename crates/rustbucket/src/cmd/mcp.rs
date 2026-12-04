//! `rustbucket mcp serve`: a session's tools for an MCP client that launches
//! this process and speaks to it over stdio.
//!
//! The process holds no behavior. The MCP server is `rb_mcp::server`, and
//! its tool host sends each list and call to the daemon as a typed request:
//! the daemon judges the call with the session's permission policy, runs the
//! hooks, caps the output and, when the call asks, shows an approval to the
//! session's attached clients. Nothing but MCP messages is written to stdout.

use crate::cli::{McpAction, McpServeArgs};
use anyhow::{Context, Result, anyhow, bail};
use async_trait::async_trait;
use rb_agent::session::store::SessionStore;
use rb_client::client::{DaemonClient, Incoming};
use rb_client::daemon::DaemonPaths;
use rb_engine::config::AppConfig;
use rb_ipc::{AskAction, ClientRequest, ImagePayload, ServedToolStatus, ServerEvent};
use rb_mcp::server::{
    BindingId, CallCtx, CallFailure, ProgressSink, ServeOptions, ToolHost, ToolServer, serve_on,
};
use rb_schema::tool::ToolDescriptor;
use rb_tools::ToolOutput;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::signal::unix::{SignalKind, signal};

/// How long the daemon may take to answer a request that is not a call.
const REPLY_TIMEOUT: Duration = Duration::from_secs(30);

pub async fn run(
    config: &AppConfig,
    paths: &DaemonPaths,
    action: &McpAction,
    add_dirs: Vec<String>,
    plugin_dirs: Vec<String>,
) -> Result<()> {
    match action {
        McpAction::Serve(args) => serve(config, paths, args, add_dirs, plugin_dirs).await,
    }
}

/// The session the server serves, and whether this process made it.
struct Binding {
    session_id: String,
    owned: bool,
}

async fn serve(
    config: &AppConfig,
    paths: &DaemonPaths,
    args: &McpServeArgs,
    add_dirs: Vec<String>,
    plugin_dirs: Vec<String>,
) -> Result<()> {
    let client = connect(config, paths, args).await?;
    let binding = bind(&client, config, args, add_dirs, plugin_dirs).await?;
    // On stderr, which an MCP client keeps for its logs: stdout is the
    // protocol's.
    eprintln!(
        "rustbucket mcp: serving the tools of session {}",
        binding.session_id
    );
    let host = DaemonHost::start(client.clone());
    // The daemon says when the session's tools change, and the client is told.
    ask(
        &client,
        ClientRequest::WatchServedTools {
            session_id: binding.session_id.clone(),
        },
    )
    .await?;
    let server = ToolServer::new(
        Arc::new(host),
        BindingId::new(&binding.session_id),
        ServeOptions::default(),
    );
    let result = async {
        let connection = serve_on(server, tokio::io::stdin(), tokio::io::stdout())
            .await
            .map_err(|e| anyhow!(e))?;
        let mut sigint = signal(SignalKind::interrupt())?;
        let mut sigterm = signal(SignalKind::terminate())?;
        tokio::select! {
            () = connection.wait() => {}
            _ = sigint.recv() => {}
            _ = sigterm.recv() => {}
        }
        Ok(())
    }
    .await;
    // A session this process made has no other owner: closing it also ends
    // the calls still running in it.
    if binding.owned {
        let _ = tokio::time::timeout(
            REPLY_TIMEOUT,
            client.request(ClientRequest::CloseSession {
                session_id: binding.session_id.clone(),
            }),
        )
        .await;
    }
    result
}

/// Connect to the daemon. A session that exists lives in a daemon that runs,
/// so naming one never starts a daemon.
async fn connect(
    config: &AppConfig,
    paths: &DaemonPaths,
    args: &McpServeArgs,
) -> Result<DaemonClient> {
    if args.session.is_some() {
        if !config.socket_path.exists() {
            bail!("no daemon is running: open the session first");
        }
    } else {
        crate::run::ensure_daemon(paths, &crate::run::daemon_launcher())
            .await
            .context("cannot start the daemon")?;
    }
    // No person is at this connection: the MCP client's own user is not one
    // of the session's `clients`.
    DaemonClient::connect_with(
        &config.socket_path,
        "mcp-serve",
        rb_ipc::ClientKind::Headless,
    )
    .await
    .context("cannot reach the daemon")
}

/// The session to serve: the one named, which must be open, or a new
/// headless one.
async fn bind(
    client: &DaemonClient,
    config: &AppConfig,
    args: &McpServeArgs,
    add_dirs: Vec<String>,
    plugin_dirs: Vec<String>,
) -> Result<Binding> {
    if let Some(named) = &args.session {
        // The id as typed may be the start of one.
        let store = SessionStore::new(config.paths.sessions_dir.clone());
        let session_id = match store.resolve(named).await {
            Ok(entry) => entry.id,
            Err(_) => named.clone(),
        };
        let reply = ask(
            client,
            ClientRequest::GetSessionStatus {
                session_id: session_id.clone(),
            },
        )
        .await?;
        let live = reply
            .iter()
            .any(|event| matches!(event, ServerEvent::SessionStatus { live: true, .. }));
        if !live {
            bail!(
                "session {session_id} is not open in the daemon: open it first, with `rustbucket --resume \
                 {session_id}`"
            );
        }
        return Ok(Binding {
            session_id,
            owned: false,
        });
    }

    let cwd = match &args.cwd {
        Some(path) => std::path::absolute(path)
            .with_context(|| format!("cannot resolve --cwd {}", path.display()))?,
        None => std::env::current_dir().context("no working directory")?,
    };
    let (provider, model) = crate::run::defaults(client.handshake(), config);
    let reply = ask(
        client,
        ClientRequest::OpenSession {
            resume: None,
            provider,
            model,
            cwd: cwd.to_string_lossy().into_owned(),
            add_dirs,
            plugin_dirs,
            trust_workspace: false,
            grants: Vec::new(),
            session_id: None,
            selection_override: None,
            self_dev: false,
        },
    )
    .await?;
    let session_id = reply
        .iter()
        .find_map(|event| match event {
            ServerEvent::SessionOpened { session_id, .. } => Some(session_id.clone()),
            _ => None,
        })
        .ok_or_else(|| anyhow!("the daemon did not open a session"))?;
    // Nobody can answer an approval here: a call that would ask is denied.
    // Setting it up is one request after another, and a failure closes the
    // session this process just made.
    let setup = async {
        // Once detached, no client holds the session, so a process that is
        // killed could not close it. The daemon does, when this connection
        // ends.
        ask(
            client,
            ClientRequest::CloseSessionOnDisconnect {
                session_id: session_id.clone(),
            },
        )
        .await?;
        ask(
            client,
            ClientRequest::SetRunOptions {
                session_id: session_id.clone(),
                append_system_prompt: None,
                max_turns: None,
                on_ask: Some(AskAction::Deny),
                agent: None,
                permission_mode: None,
                child: false,
            },
        )
        .await?;
        if let Some(mode) = &args.permission_mode {
            ask(
                client,
                ClientRequest::SetPermissionMode {
                    session_id: session_id.clone(),
                    mode: mode.clone(),
                },
            )
            .await?;
        }
        // Opening attached this connection, which cannot approve anything.
        ask(
            client,
            ClientRequest::DetachSession {
                session_id: session_id.clone(),
            },
        )
        .await
    }
    .await;
    if let Err(e) = setup {
        let _ = ask(client, ClientRequest::CloseSession { session_id }).await;
        return Err(e);
    }
    Ok(Binding {
        session_id,
        owned: true,
    })
}

/// One request and its reply. An `Error` in the reply is the request's
/// failure.
async fn ask(client: &DaemonClient, request: ClientRequest) -> Result<Vec<ServerEvent>> {
    let events = tokio::time::timeout(REPLY_TIMEOUT, client.request(request))
        .await
        .map_err(|_| anyhow!("the daemon did not answer"))??;
    for event in &events {
        if let ServerEvent::Error { message, .. } = event {
            bail!("{message}");
        }
    }
    Ok(events)
}

/// The daemon's session as the tools an MCP server serves.
struct DaemonHost {
    client: DaemonClient,
    /// Moves each time the daemon says the session's tools changed.
    changes: tokio::sync::watch::Sender<u64>,
    /// Where each running call's progress goes, by the id the call has on
    /// this connection.
    progress: Arc<Mutex<HashMap<String, ProgressSink>>>,
    next: AtomicU64,
}

impl DaemonHost {
    /// A host over `client`, which also forwards the progress the daemon
    /// pushes for calls.
    fn start(client: DaemonClient) -> Self {
        let progress: Arc<Mutex<HashMap<String, ProgressSink>>> = Arc::default();
        let pump = progress.clone();
        let reader = client.clone();
        let (changes, _) = tokio::sync::watch::channel(0);
        let changed = changes.clone();
        tokio::spawn(async move {
            while let Some(message) = reader.next_message().await {
                match message {
                    Incoming::Server(ServerEvent::ServedToolProgress { call_id, message }) => {
                        let sink = pump
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .get(&call_id)
                            .cloned();
                        if let Some(sink) = sink {
                            sink(message);
                        }
                    }
                    Incoming::Server(ServerEvent::ServedToolsChanged { .. }) => {
                        changed.send_modify(|count| *count += 1);
                    }
                    _ => {}
                }
            }
        });
        Self {
            client,
            changes,
            progress,
            next: AtomicU64::new(1),
        }
    }
}

/// Stops forwarding a call's progress when the call ends or is dropped.
struct Forwarding {
    progress: Arc<Mutex<HashMap<String, ProgressSink>>>,
    call_id: String,
}

impl Drop for Forwarding {
    fn drop(&mut self) {
        self.progress
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.call_id);
    }
}

#[async_trait]
impl ToolHost for DaemonHost {
    async fn list_tools(&self, binding: &BindingId) -> Result<Vec<ToolDescriptor>, String> {
        let events = ask(
            &self.client,
            ClientRequest::ListServedTools {
                session_id: binding.0.clone(),
            },
        )
        .await
        .map_err(|e| format!("{e:#}"))?;
        events
            .into_iter()
            .find_map(|event| match event {
                ServerEvent::ServedTools { tools, .. } => Some(tools),
                _ => None,
            })
            .ok_or_else(|| "the daemon did not list the tools".to_string())
    }

    fn tools_changed(&self, _binding: &BindingId) -> Option<tokio::sync::watch::Receiver<u64>> {
        Some(self.changes.subscribe())
    }

    async fn call_tool(
        &self,
        binding: &BindingId,
        name: &str,
        arguments: serde_json::Value,
        ctx: CallCtx,
    ) -> Result<ToolOutput, CallFailure> {
        let call_id = format!("c{}", self.next.fetch_add(1, Ordering::Relaxed));
        self.progress
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(call_id.clone(), ctx.progress.clone());
        let _forwarding = Forwarding {
            progress: self.progress.clone(),
            call_id: call_id.clone(),
        };
        let request = self.client.request(ClientRequest::CallServedTool {
            session_id: binding.0.clone(),
            call_id: call_id.clone(),
            name: name.to_string(),
            arguments,
            tool_use_id: ctx.tool_use_id.clone(),
        });
        tokio::pin!(request);
        let mut cancel_sent = false;
        let reply = loop {
            tokio::select! {
                reply = &mut request => break reply,
                // The daemon ends the call and answers it, so the wait goes
                // on for that answer.
                () = ctx.cancel.cancelled(), if !cancel_sent => {
                    cancel_sent = true;
                    let _ = self
                        .client
                        .send(ClientRequest::CancelServedTool { call_id: call_id.clone() })
                        .await;
                }
            }
        };
        let events = reply.map_err(|e| CallFailure::Failed(format!("{e:#}")))?;
        for event in events {
            match event {
                ServerEvent::ServedToolResult {
                    text,
                    is_error,
                    status,
                    images,
                    ..
                } => {
                    return match status {
                        ServedToolStatus::Done => Ok(ToolOutput {
                            text,
                            is_error,
                            display: None,
                            images: tool_images(images),
                            stop_turn: false,
                            park: false,
                        }),
                        ServedToolStatus::UnknownTool => Err(CallFailure::UnknownTool),
                        ServedToolStatus::BadArguments => Err(CallFailure::BadArguments(text)),
                    };
                }
                ServerEvent::Error { message, .. } => return Err(CallFailure::Failed(message)),
                _ => {}
            }
        }
        Err(CallFailure::Failed(
            "the daemon ended the call without a result".to_string(),
        ))
    }
}

/// The pictures of a served result, as the bytes the MCP reply carries. One
/// that is not base64 is left out: the daemon wrote it, so none should be.
fn tool_images(images: Vec<ImagePayload>) -> Vec<rb_tools::ToolImage> {
    use base64::Engine as _;
    images
        .into_iter()
        .filter_map(|image| {
            let data = base64::engine::general_purpose::STANDARD
                .decode(image.data.trim())
                .ok()?;
            Some(rb_tools::ToolImage {
                name: Some(image.name),
                media_type: image.media_type,
                data,
            })
        })
        .collect()
}
