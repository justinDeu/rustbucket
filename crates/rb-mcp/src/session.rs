//! The MCP servers of one session.

use crate::client::http::{AuthFile, LoginIo};
use crate::client::launch::{DefaultLauncher, Launcher};
use crate::client::server::Server;
use crate::config::{ServerSpec, TransportSpec};
use crate::names::{DEFAULT_NAME_CAP, Namer};
use crate::tool::McpTool;
use crate::{EventSink, PromptMessage, ResourceBody};
use rb_schema::ipc::{McpResourceInfo, McpServerInfo, McpServerState};
use rb_tools::Tool;
use rb_tools::exec::Exec;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// How servers start and calls run. Shared by every session of a host.
#[derive(Clone)]
pub struct McpOptions {
    /// The longest tool name the model sees.
    pub name_cap: usize,
    /// How long a server may take to start, through its first tool list,
    /// unless its entry says otherwise.
    pub startup_timeout: Duration,
    /// How long a call may go without an answer or progress.
    pub idle_timeout: Duration,
    pub launcher: Arc<dyn Launcher>,
    /// Where stdio servers and `headersHelper` commands start. A host's
    /// wrappers rewrite every one of them, to run them in a sandbox.
    pub exec: Exec,
    /// Where remote servers' tokens live. `None` keeps no tokens.
    pub auth: Option<Arc<AuthFile>>,
    /// How a server's questions reach the user. `None` declines them, and
    /// the user hears that it did.
    pub elicitor: Option<Arc<dyn crate::Elicitor>>,
}

impl Default for McpOptions {
    fn default() -> Self {
        Self {
            name_cap: DEFAULT_NAME_CAP,
            startup_timeout: Duration::from_secs(30),
            idle_timeout: Duration::from_secs(300),
            launcher: Arc::new(DefaultLauncher),
            exec: Exec::local(),
            auth: None,
            elicitor: None,
        }
    }
}

/// What a session tells its servers.
#[derive(Clone, Debug)]
pub struct SessionContext {
    pub session_id: String,
    /// Where stdio servers run, and `${workspaceFolder}`.
    pub project_dir: PathBuf,
    /// Answered to `roots/list`: the working directory and the workspace
    /// roots.
    pub roots: Vec<PathBuf>,
    /// Where images and other binary content from servers are saved. The
    /// session's tool-output directory, so `read_file` reads them.
    pub media_dir: PathBuf,
}

/// How a server starts when its session opens.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartAs {
    /// Connect in the background now.
    Start,
    /// A project server the user has not approved.
    AwaitApproval,
    /// Turned off.
    Off,
}

pub(crate) struct SessionShared {
    pub context: SessionContext,
    pub options: McpOptions,
    pub events: EventSink,
    names: Mutex<Names>,
}

struct Names {
    namer: Namer,
    given: BTreeMap<(String, String), String>,
}

impl SessionShared {
    /// The name the model sees for `raw` on `server`, the same every time it
    /// is asked within the session.
    pub fn qualify(&self, server: &str, raw: &str) -> String {
        let mut names = self.names.lock().unwrap_or_else(|e| e.into_inner());
        let key = (server.to_string(), raw.to_string());
        if let Some(name) = names.given.get(&key) {
            return name.clone();
        }
        let name = names.namer.qualify(server, raw);
        names.given.insert(key, name.clone());
        name
    }

    /// What every stdio server finds in its environment besides the
    /// daemon's.
    pub fn child_env(&self) -> BTreeMap<String, String> {
        BTreeMap::from([
            (
                "RUSTBUCKET_PROJECT_DIR".to_string(),
                self.context.project_dir.to_string_lossy().into_owned(),
            ),
            (
                "RUSTBUCKET_SESSION_ID".to_string(),
                self.context.session_id.clone(),
            ),
        ])
    }
}

/// The servers of one session. The daemon owns every connection: a client
/// never talks to a server.
pub struct McpSession {
    shared: Arc<SessionShared>,
    servers: BTreeMap<String, Arc<Server>>,
}

impl McpSession {
    pub fn new(
        context: SessionContext,
        options: McpOptions,
        events: EventSink,
        servers: Vec<(ServerSpec, StartAs)>,
    ) -> Self {
        let shared = Arc::new(SessionShared {
            names: Mutex::new(Names {
                namer: Namer::new(options.name_cap),
                given: BTreeMap::new(),
            }),
            context,
            options,
            events,
        });
        let servers = servers
            .into_iter()
            .map(|(spec, start)| {
                let state = match start {
                    StartAs::Start => McpServerState::Pending,
                    StartAs::AwaitApproval => McpServerState::NeedsApproval,
                    StartAs::Off => McpServerState::Disabled,
                };
                (spec.name.clone(), Server::new(spec, shared.clone(), state))
            })
            .collect();
        Self { shared, servers }
    }

    /// Start every server that may start, in the background.
    pub fn start(&self) {
        for server in self.servers.values() {
            if server.state() == McpServerState::Pending {
                server.start();
            }
        }
    }

    /// Wait until no server is connecting, or `limit` passed.
    pub async fn settle(&self, limit: Duration) {
        let waits = self.servers.values().map(|server| server.settled(limit));
        futures_util::future::join_all(waits).await;
    }

    /// The tools of the session's servers, sorted by name.
    pub fn tools(&self) -> Vec<Arc<dyn Tool>> {
        let mut tools: Vec<Arc<dyn Tool>> = Vec::new();
        for server in self.servers.values() {
            for remote in server.tools() {
                tools.push(Arc::new(McpTool::new(server.clone(), remote)));
            }
        }
        tools.sort_by(|a, b| a.descriptor().name.cmp(&b.descriptor().name));
        tools
    }

    pub fn status(&self) -> Vec<McpServerInfo> {
        self.servers.values().map(|server| server.info()).collect()
    }

    pub fn resources(&self) -> Vec<McpResourceInfo> {
        self.servers
            .values()
            .flat_map(|server| server.resources())
            .collect()
    }

    pub fn spec(&self, server: &str) -> Option<&ServerSpec> {
        self.servers.get(server).map(|s| &s.spec)
    }

    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.servers.keys().map(String::as_str)
    }

    fn server(&self, name: &str) -> Result<&Arc<Server>, String> {
        self.servers
            .get(name)
            .ok_or_else(|| format!("no MCP server named \"{name}\" in this session"))
    }

    /// The messages of prompt `prompt` of `server`.
    pub async fn get_prompt(
        &self,
        server: &str,
        prompt: &str,
        arguments: BTreeMap<String, String>,
    ) -> Result<Vec<PromptMessage>, String> {
        let server = self.server(server)?;
        let info = server
            .prompts()
            .into_iter()
            .find(|p| p.name == prompt)
            .ok_or_else(|| format!("MCP server {} has no prompt \"{prompt}\"", server.spec.name))?;
        let missing: Vec<&str> = info
            .arguments
            .iter()
            .filter(|a| a.required && !arguments.contains_key(&a.name))
            .map(|a| a.name.as_str())
            .collect();
        if !missing.is_empty() {
            let usage: Vec<String> = info
                .arguments
                .iter()
                .map(|a| {
                    if a.required {
                        format!("<{}>", a.name)
                    } else {
                        format!("[{}]", a.name)
                    }
                })
                .collect();
            return Err(format!(
                "missing {}: usage /{}:{} {}",
                missing.join(", "),
                server.spec.name,
                prompt,
                usage.join(" ")
            ));
        }
        server.get_prompt(prompt, arguments).await
    }

    pub async fn read_resource(&self, server: &str, uri: &str) -> Result<ResourceBody, String> {
        self.server(server)?.read_resource(uri).await
    }

    /// Stop `server` if it runs and start it again.
    pub async fn reconnect(&self, server: &str) -> Result<(), String> {
        let server = self.server(server)?;
        match server.state() {
            McpServerState::NeedsApproval => {
                Err(format!("approve MCP server {} first", server.spec.name))
            }
            McpServerState::Disabled => Err(format!(
                "MCP server {} is turned off; enable it first",
                server.spec.name
            )),
            _ => {
                server.reconnect().await;
                Ok(())
            }
        }
    }

    pub async fn disable(&self, server: &str) -> Result<(), String> {
        self.server(server)?.stop(McpServerState::Disabled).await;
        Ok(())
    }

    /// Start a server that was off. A project server that still waits for
    /// approval keeps waiting.
    pub async fn enable(&self, server: &str, approved: bool) -> Result<(), String> {
        let server = self.server(server)?;
        if server.state() != McpServerState::Disabled {
            return Ok(());
        }
        if approved {
            server.reconnect().await;
        } else {
            server.stop(McpServerState::NeedsApproval).await;
        }
        Ok(())
    }

    /// Let a server that waited for approval start.
    pub async fn approve(&self, server: &str) -> Result<(), String> {
        let server = self.server(server)?;
        if server.state() == McpServerState::NeedsApproval {
            server.reconnect().await;
        }
        Ok(())
    }

    /// Sign in to a remote server, then connect it. A server that waits for
    /// approval is refused before any request reaches it. A server that is
    /// off keeps the tokens and stays off.
    pub async fn login(&self, server: &str, io: LoginIo) -> Result<(), String> {
        let server = self.server(server)?;
        if server.state() == McpServerState::NeedsApproval {
            return Err(format!("approve MCP server {} first", server.spec.name));
        }
        let TransportSpec::Http { url, oauth, .. } = &server.spec.transport else {
            return Err(format!(
                "MCP server {} is not a remote server",
                server.spec.name
            ));
        };
        let auth = self
            .shared
            .options
            .auth
            .as_ref()
            .ok_or("this host keeps no MCP sign-ins")?;
        crate::client::http::login(auth, url, oauth.as_ref(), io)
            .await
            .map_err(|message| server.spec.redact(&message))?;
        reconnect_if_allowed(server).await;
        Ok(())
    }

    /// Forget a remote server's tokens and connect it again without them.
    /// A server that waits for approval or is off stays as it is.
    pub async fn logout(&self, server: &str) -> Result<(), String> {
        let server = self.server(server)?;
        let TransportSpec::Http { url, .. } = &server.spec.transport else {
            return Err(format!(
                "MCP server {} is not a remote server",
                server.spec.name
            ));
        };
        if let Some(auth) = &self.shared.options.auth {
            auth.remove(url).map_err(|e| e.to_string())?;
        }
        reconnect_if_allowed(server).await;
        Ok(())
    }

    /// Stop every server. Each gets its stdin closed, a moment to exit, then
    /// SIGTERM and SIGKILL on its process group.
    pub async fn close(&self) {
        let stops = self
            .servers
            .values()
            .map(|server| server.stop(McpServerState::Disabled));
        futures_util::future::join_all(stops).await;
    }
}

/// Start `server` again after its sign-in changed, unless the user has not
/// approved it or turned it off: neither a sign-in nor a sign-out stands in
/// for those decisions.
async fn reconnect_if_allowed(server: &Arc<Server>) {
    if !matches!(
        server.state(),
        McpServerState::NeedsApproval | McpServerState::Disabled
    ) {
        server.reconnect().await;
    }
}
