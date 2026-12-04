//! MCP servers per session.
//!
//! When a session opens, the server files are read (the `mcp.json` of each
//! enabled plugin, then the user's `<config>/mcp.json`, then the project's
//! `.mcp.json` and `.rustbucket/mcp.json`, the whole entry of the later file winning), and a [`McpSession`] starts
//! the servers in the background. Each turn takes the built-in tools plus the
//! tools of the session's servers, so a server that comes up or changes its
//! list joins at the next turn and never mid-turn. A child agent uses its
//! parent's servers.
//!
//! A project server does not start until the user trusts the workspace
//! (`rustbucket trust`, or `--trust` on a headless run) or approves that server alone
//! in `/mcp`. The approval names the server's command or URL, so a project
//! that changes it asks again, and both live in the `TrustStore`. Turning a
//! server off is remembered for the project too.

pub(crate) mod host;

use crate::Engine;
use crate::config::trust::TrustStore;
use anyhow::{Result, anyhow};
use rb_ipc::{McpAction, MentionPayload, ServerEvent};
use rb_mcp::config::trust::ServerDecisions;
use rb_mcp::config::{Scope, ServerSpec, expand::Expander, json, layers};
use rb_mcp::{AuthFile, LoginIo, McpEvent, McpOptions, McpSession, SessionContext, StartAs};
use rb_schema::registry::{Grant, Layer, Origin, Replace};
use rb_schema::tool::PermissionParamSpec;
use rb_schema::transcript::{ContentBlock, TranscriptMessage};
use rb_tools::{ToolRegistry, ToolSet};
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::oneshot;

/// The longest resource text a mention carries, as for a file mention.
const RESOURCE_MENTION_MAX_BYTES: usize = 256 * 1024;

/// Every session's servers, and what the user decided about servers.
pub(crate) struct McpHub {
    sessions: std::sync::RwLock<HashMap<String, Arc<OpenServers>>>,
    decisions: ServerDecisions,
    auth: Arc<AuthFile>,
    /// Sign-ins waiting for their redirect, by session and server.
    logins: std::sync::Mutex<HashMap<(String, String), oneshot::Sender<String>>>,
}

/// One session's servers and where they came from.
pub(crate) struct OpenServers {
    pub session: McpSession,
    project: PathBuf,
    connect_wait: Duration,
    problems: Vec<String>,
}

impl McpHub {
    pub(crate) fn new(paths: &crate::config::Paths) -> Self {
        Self {
            sessions: Default::default(),
            decisions: ServerDecisions::load(paths.data_dir.join("mcp").join("servers.json")),
            auth: AuthFile::new(paths.secrets_path.clone()),
            logins: Default::default(),
        }
    }

    /// The names of the tools the session's servers offer right now, without
    /// waiting for one that is still connecting.
    pub(crate) fn connected_tool_names(&self, session_id: &str) -> Vec<String> {
        self.get(session_id)
            .map(|open| {
                open.session
                    .tools()
                    .iter()
                    .map(|tool| tool.descriptor().name.clone())
                    .collect()
            })
            .unwrap_or_default()
    }

    fn get(&self, session_id: &str) -> Option<Arc<OpenServers>> {
        self.sessions
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(session_id)
            .cloned()
    }
}

/// The most a server file holds. Nothing real comes near it. The cap and the
/// regular-file check keep a project's link to a device from filling memory
/// before the user has trusted anything.
const SERVER_FILE_MAX_BYTES: u64 = 4 << 20;

/// The server files of a session, lowest layer first, and what reading them
/// found. `rb_dirs` holds the project's one `.rustbucket` directory the workspace
/// trust covers (`project_config_dir`): the project's `.rustbucket/mcp.json` is read
/// only when `project/.rustbucket` is it. A `.rustbucket` the walk leaves out, because
/// another user owns it or can write beside it, is not hashed, and a trusted
/// workspace starts its servers without asking again.
pub(crate) fn read_server_files(
    config_dir: &Path,
    project: &Path,
    rb_dirs: &[PathBuf],
    expander: &Expander,
    plugin_files: &[crate::plugins::McpFile],
) -> (Vec<ServerSpec>, Vec<String>) {
    let mut problems = Vec::new();
    let mut layers_found = Vec::new();
    // The plugins' files are the lowest layer, in load order: the user's and
    // the project's entries replace them.
    for file in plugin_files {
        let mut expander = expander.clone();
        expander.plugin_dir = file.dir.clone();
        let parsed = json::parse(&file.text, Scope::Plugin, &file.source, &expander);
        problems.extend(parsed.problems);
        layers_found.push(parsed.servers);
    }
    let project_rb = project.join(".rustbucket");
    let mut files = vec![
        (config_dir.join("mcp.json"), Scope::User),
        (project.join(".mcp.json"), Scope::Project),
    ];
    if rb_dirs.contains(&project_rb) {
        files.push((project_rb.join("mcp.json"), Scope::Project));
    }
    for (path, scope) in files {
        let Some(text) = crate::safe_read::read_regular_text(&path, SERVER_FILE_MAX_BYTES) else {
            continue;
        };
        let parsed = json::parse(&text, scope, &path.to_string_lossy(), expander);
        problems.extend(parsed.problems);
        layers_found.push(parsed.servers);
    }
    let (servers, notes) = layers::merge(layers_found);
    problems.extend(notes);
    (servers, problems)
}

/// A problem the MCP files or `rb.opt.mcp` had, as a config error. A
/// declaration problem points at the `file:line` of the assignment.
pub(crate) fn mcp_config_error(host: &crate::script::LuaHost, problem: &str) -> crate::ConfigError {
    let path = problem
        .strip_prefix("MCP declaration ")
        .and_then(|rest| rest.split_once(':'))
        .and_then(|(name, _)| host.mcp_server_source(name))
        .unwrap_or_else(|| "mcp".to_string());
    crate::ConfigError {
        path,
        message: problem.to_string(),
    }
}

impl Engine {
    /// Resolve whole-entry precedence before validating user declarations.
    /// Reload stores this exact result so open cannot read a different set of files.
    pub(crate) fn resolve_mcp_specs(
        &self,
        cwd: &Path,
        project: &Path,
        expander: &Expander,
        runtime: Option<&crate::session_runtime::SessionRuntime>,
    ) -> (Vec<ServerSpec>, Vec<String>) {
        let plugin_files = runtime
            .map(|r| r.plugins.set.mcp_files())
            .unwrap_or_default();
        // The project's one layer, the `.rustbucket/` its trust covers.
        let rb_dirs: Vec<PathBuf> = rb_tools::workspace::project_config_dir(cwd)
            .into_iter()
            .collect();
        let (mut specs, mut problems) = read_server_files(
            &self.paths.config_dir,
            project,
            &rb_dirs,
            expander,
            &plugin_files,
        );
        if let Some(runtime) = runtime {
            for (name, declaration) in runtime.host.configured_mcp_servers() {
                if specs
                    .iter()
                    .any(|s| s.name == name && s.scope == Scope::Project)
                {
                    continue;
                }
                specs.retain(|s| s.name != name);
                if let Some(declaration) = declaration {
                    match json::declaration(&name, &declaration, expander) {
                        Ok(spec) => specs.push(spec),
                        Err(problem) => {
                            problems.push(format!("MCP declaration {name}: {problem}"));
                        }
                    }
                }
            }
        }
        (specs, problems)
    }

    /// Read the session's server files and start its servers in the
    /// background. Returns the events that tell the client: the server list,
    /// and a note for each project server that waits for approval.
    pub(crate) async fn open_mcp(
        &self,
        session_id: &str,
        cwd: &Path,
        roots: Vec<PathBuf>,
    ) -> Vec<ServerEvent> {
        self.close_mcp(session_id).await;
        let config = crate::config::McpConfig::default();
        let project = crate::hooks::project_root(cwd)
            .map(PathBuf::from)
            .unwrap_or_else(|| cwd.to_path_buf());
        let mut expander = Expander::new(crate::config::process_env());
        expander.project_dir = Some(project.clone());
        expander
            .denied
            .extend(self.provider_key_vars(session_id).await);
        let runtime = self.get_runtime(session_id).await;
        let config = runtime.as_ref().map_or_else(
            || config.clone(),
            |runtime| runtime.host.configured_mcp(config.clone()),
        );
        let workspace_trusted = runtime
            .as_ref()
            .is_some_and(|runtime| runtime.plugins.trust.allows());
        let (specs, problems) = runtime
            .as_ref()
            .and_then(|runtime| runtime.mcp_snapshot.clone())
            .unwrap_or_else(|| {
                self.resolve_mcp_specs(cwd, &project, &expander, runtime.as_deref())
            });
        let decisions = &self.mcp.decisions;
        let trust = TrustStore::at(&self.paths.state_path);
        let mut notes = Vec::new();
        let servers: Vec<(ServerSpec, StartAs)> = specs
            .into_iter()
            .map(|spec| {
                let start = if !spec.enabled || decisions.is_disabled(&project, &spec.name) {
                    StartAs::Off
                } else if spec.scope == Scope::Project
                    && !workspace_trusted
                    && !trust.mcp_server_approved(&project, &spec.name, &spec.fingerprint())
                {
                    notes.push(approval_note(&spec));
                    StartAs::AwaitApproval
                } else {
                    StartAs::Start
                };
                (spec, start)
            })
            .collect();
        let bus = self.get_bus(session_id).await;
        let events_session = session_id.to_string();
        let sink: rb_mcp::EventSink = Arc::new(move |event| {
            let Some(bus) = &bus else { return };
            match event {
                McpEvent::Status(server) => {
                    bus.send(ServerEvent::McpServerStatus {
                        session_id: events_session.clone(),
                        server: *server,
                    });
                }
                McpEvent::Notice { text, .. } => bus.send(ServerEvent::Info { message: text }),
                McpEvent::AuthUrl { server, url } => bus.send(ServerEvent::McpAuthUrl {
                    session_id: events_session.clone(),
                    server,
                    url,
                }),
            }
        });
        let media_dir = self.store.tool_output_dir(session_id);
        let options = McpOptions {
            name_cap: config.name_cap,
            startup_timeout: Duration::from_millis(config.startup_timeout_ms),
            idle_timeout: Duration::from_millis(config.call_idle_timeout_ms),
            auth: Some(self.mcp.auth.clone()),
            // A stdio server is a process of the session: the wrappers its
            // scripts registered apply to it like to a shell call.
            exec: match &runtime {
                Some(runtime) => self.exec.clone().with_wrapper(runtime.host.exec_wrapper()),
                None => self.exec.clone(),
            },
            elicitor: Some(Arc::new(crate::questions::SessionElicitor {
                questions: self.questions.clone(),
                session_id: session_id.to_string(),
            })),
            ..McpOptions::default()
        };
        let session = McpSession::new(
            SessionContext {
                session_id: session_id.to_string(),
                project_dir: project.clone(),
                roots,
                media_dir,
            },
            options,
            sink,
            servers,
        );
        session.start();
        let open = Arc::new(OpenServers {
            session,
            project,
            connect_wait: Duration::from_millis(config.connect_wait_ms),
            problems,
        });
        // A session with no servers and nothing wrong in the files says
        // nothing, so a client that knows no MCP sees no change.
        let mut events = Vec::new();
        if !open.session.status().is_empty() || !open.problems.is_empty() {
            events.push(servers_event(session_id, &open));
        }
        for note in notes {
            events.push(ServerEvent::MessageAdded {
                message: TranscriptMessage::system_text(note),
            });
        }
        self.mcp
            .sessions
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(session_id.to_string(), open);
        events
    }

    /// The environment variables providers read their keys from, the
    /// daemon's and the session's own: a project server's URL and headers
    /// may not read them, whatever a user's init.lua names them.
    async fn provider_key_vars(&self, session_id: &str) -> Vec<String> {
        let mut providers = self.providers.registry().await.as_ref().clone();
        if let Some(runtime) = self.get_runtime(session_id).await {
            providers.extend(runtime.providers().unwrap_or_default());
        }
        providers
            .iter()
            .filter_map(|p| p.api_key_env().map(str::to_string))
            .collect()
    }

    /// Stop a session's servers.
    pub(crate) async fn close_mcp(&self, session_id: &str) {
        let open = self
            .mcp
            .sessions
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(session_id);
        if let Some(open) = open {
            open.session.close().await;
        }
    }

    /// Stop every session's servers, at daemon shutdown.
    pub async fn close_all_mcp(&self) {
        let all: Vec<Arc<OpenServers>> = self
            .mcp
            .sessions
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .drain()
            .map(|(_, open)| open)
            .collect();
        futures_util::future::join_all(all.iter().map(|open| open.session.close())).await;
    }

    /// The tools a turn of `session_id` runs with: the built-in ones and
    /// those of the session's MCP servers, after waiting a moment for
    /// servers still starting. A child agent passes the session at the top
    /// of its tree.
    pub(crate) async fn tools_with_mcp(&self, session_id: &str) -> ToolSet {
        let builtin = self.tools();
        let Some(open) = self.mcp.get(session_id) else {
            return builtin;
        };
        open.session.settle(open.connect_wait).await;
        let mcp_tools = open.session.tools();
        if mcp_tools.is_empty() {
            return builtin;
        }
        let mut registry = ToolRegistry::new();
        for (name, tool) in builtin.iter() {
            let _ = registry.register(
                name,
                tool.clone(),
                Origin::new(Layer::Builtin),
                Replace::No,
                Grant::Owner,
            );
        }
        for tool in mcp_tools {
            let descriptor = tool.descriptor().clone();
            let server = descriptor.permission.params.iter().find_map(|p| match p {
                PermissionParamSpec::Mcp { server, .. } => Some(server.clone()),
                _ => None,
            });
            let layer = match server.as_deref().and_then(|s| open.session.spec(s)) {
                Some(spec) if spec.scope == Scope::Project => Layer::Project,
                Some(spec) if spec.scope == Scope::Plugin => Layer::Plugin,
                _ => Layer::User,
            };
            let origin = Origin {
                layer,
                plugin: None,
                source: server.map(|s| format!("mcp:{s}")),
            };
            if let Err(e) =
                registry.register(&descriptor.name, tool, origin, Replace::No, Grant::Owner)
            {
                tracing::warn!(target: "rustbucket::mcp", "tool left out: {e}");
            }
        }
        ToolSet::snapshot(&registry)
    }

    /// What the session's servers are doing right now: their state, and the
    /// prompts the connected ones offer. Empty for a session with none.
    pub(crate) fn mcp_servers(&self, session_id: &str) -> Vec<rb_ipc::McpServerInfo> {
        self.mcp
            .get(session_id)
            .map(|open| open.session.status())
            .unwrap_or_default()
    }

    /// The session's servers. Replies `McpServers`.
    pub async fn mcp_status(&self, session_id: &str) -> Result<Vec<ServerEvent>> {
        let open = self.mcp_session(session_id)?;
        Ok(vec![servers_event(session_id, &open)])
    }

    /// The resources of the session's servers. Replies `McpResources`.
    pub async fn mcp_resources(&self, session_id: &str) -> Result<Vec<ServerEvent>> {
        let open = self.mcp_session(session_id)?;
        Ok(vec![ServerEvent::McpResources {
            session_id: session_id.to_string(),
            resources: open.session.resources(),
        }])
    }

    fn mcp_session(&self, session_id: &str) -> Result<Arc<OpenServers>> {
        self.mcp
            .get(session_id)
            .ok_or_else(|| anyhow!("no live session: {session_id}"))
    }

    /// Act on one of the session's servers. A sign-in shows its URL through
    /// `show_url` and waits for the browser or a pasted redirect.
    pub async fn mcp_action(
        &self,
        session_id: &str,
        server: &str,
        action: McpAction,
        show_url: Box<dyn Fn(String) + Send + Sync>,
    ) -> Result<Vec<ServerEvent>> {
        let open = self.mcp_session(session_id)?;
        let spec = open
            .session
            .spec(server)
            .cloned()
            .ok_or_else(|| anyhow!("no MCP server named \"{server}\" in this session"))?;
        let decisions = &self.mcp.decisions;
        let result = match action {
            McpAction::Reconnect => open.session.reconnect(server).await,
            McpAction::Disable => {
                decisions.set_disabled(&open.project, server, true)?;
                open.session.disable(server).await
            }
            McpAction::Enable => {
                decisions.set_disabled(&open.project, server, false)?;
                let workspace_trusted = self
                    .get_runtime(session_id)
                    .await
                    .is_some_and(|runtime| runtime.plugins.trust.allows());
                let approved = spec.scope != Scope::Project
                    || workspace_trusted
                    || TrustStore::at(&self.paths.state_path).mcp_server_approved(
                        &open.project,
                        &spec.name,
                        &spec.fingerprint(),
                    );
                open.session.enable(server, approved).await
            }
            McpAction::Approve => {
                TrustStore::at(&self.paths.state_path).approve_mcp_server(
                    &open.project,
                    &spec.name,
                    &spec.fingerprint(),
                )?;
                open.session.approve(server).await
            }
            McpAction::Login => {
                let (tx, rx) = oneshot::channel();
                let key = (session_id.to_string(), server.to_string());
                self.mcp
                    .logins
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(key.clone(), tx);
                let result = open
                    .session
                    .login(
                        server,
                        LoginIo {
                            show_url,
                            pasted: rx,
                        },
                    )
                    .await;
                self.mcp
                    .logins
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&key);
                result
            }
            McpAction::Logout => open.session.logout(server).await,
        };
        result.map_err(|e| anyhow!(e))?;
        if matches!(
            action,
            McpAction::Reconnect | McpAction::Enable | McpAction::Approve | McpAction::Login
        ) {
            open.session.settle(open.connect_wait).await;
        }
        Ok(vec![
            servers_event(session_id, &open),
            ServerEvent::McpResources {
                session_id: session_id.to_string(),
                resources: open.session.resources(),
            },
        ])
    }

    /// Hand a pasted sign-in redirect to the sign-in waiting for it.
    pub fn mcp_auth_callback(
        &self,
        session_id: &str,
        server: &str,
        redirect_url: &str,
    ) -> Result<Vec<ServerEvent>> {
        let waiting = self
            .mcp
            .logins
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&(session_id.to_string(), server.to_string()));
        match waiting {
            Some(tx) => {
                let _ = tx.send(redirect_url.to_string());
                Ok(vec![ServerEvent::Info {
                    message: format!("finishing the sign-in to {server}"),
                }])
            }
            None => Err(anyhow!("no sign-in to {server} is waiting")),
        }
    }

    /// The user message of an MCP prompt: the server's messages, run as a
    /// command the user typed (`/server:prompt typed`).
    pub(crate) async fn build_mcp_prompt(
        &self,
        session_id: &str,
        server: &str,
        prompt: &str,
        arguments: BTreeMap<String, String>,
        typed: &str,
    ) -> Result<ContentBlock> {
        let open = self.mcp_session(session_id)?;
        let messages = open
            .session
            .get_prompt(server, prompt, arguments)
            .await
            .map_err(|e| anyhow!(e))?;
        let speakers = messages.iter().any(|m| m.assistant);
        let text = messages
            .into_iter()
            .map(|m| match (speakers, m.assistant) {
                (false, _) => m.text,
                (true, true) => format!("[assistant]\n{}", m.text),
                (true, false) => format!("[user]\n{}", m.text),
            })
            .collect::<Vec<_>>()
            .join("\n\n");
        Ok(ContentBlock::SkillInvocation {
            name: format!("{server}:{prompt}"),
            args: typed.to_string(),
            prompt: text,
        })
    }

    /// The blocks of a message's mentions: files as the client read them,
    /// MCP resources read now. A resource that cannot be read is attached
    /// with the reason, so the model knows it was asked for.
    pub async fn mention_blocks(
        &self,
        session_id: &str,
        mentions: Vec<MentionPayload>,
    ) -> Vec<ContentBlock> {
        let open = self.mcp.get(session_id);
        let mut blocks = Vec::new();
        for mention in mentions {
            let Some(server) = mention.server else {
                blocks.push(ContentBlock::FileMention {
                    path: mention.path,
                    content: mention.content,
                    line_count: mention.line_count,
                    truncated: mention.truncated,
                    original_bytes: mention.original_bytes,
                });
                continue;
            };
            let read = match &open {
                Some(open) => open.session.read_resource(&server, &mention.path).await,
                None => Err("the session has no MCP servers".to_string()),
            };
            let (content, mime_type, truncated) = match read {
                Ok(body) => {
                    let truncated = body.text.len() > RESOURCE_MENTION_MAX_BYTES;
                    let text = crate::hooks::clip_text(&body.text, RESOURCE_MENTION_MAX_BYTES);
                    (text, body.mime_type, truncated)
                }
                Err(e) => (format!("[could not read the resource: {e}]"), None, false),
            };
            blocks.push(ContentBlock::ResourceMention {
                server,
                uri: mention.path,
                mime_type,
                content,
                truncated,
            });
        }
        blocks
    }
}

fn servers_event(session_id: &str, open: &OpenServers) -> ServerEvent {
    ServerEvent::McpServers {
        session_id: session_id.to_string(),
        servers: open.session.status(),
        problems: open.problems.clone(),
    }
}

/// What the user reads about a project server that waits: what it runs,
/// where, and which variables it sets, the spec's consent rule for local
/// servers. The same command means another program in another directory.
fn approval_note(spec: &ServerSpec) -> String {
    let mut note = format!(
        "Project MCP server {} ({}) wants to {} {}",
        spec.name,
        spec.source.as_deref().unwrap_or("project"),
        if spec.transport.kind() == "stdio" {
            "run"
        } else {
            "connect to"
        },
        spec.target()
    );
    if let rb_mcp::config::TransportSpec::Stdio { cwd: Some(cwd), .. } = &spec.transport {
        note.push_str(&format!(" in {:?}", spec.redact(cwd)));
    }
    let names = spec.env_names();
    if !names.is_empty() {
        note.push_str(&format!(" (setting {})", names.join(", ")));
    }
    note.push_str(&format!(
        ". It stays off until you approve it: /mcp approve {}",
        spec.name
    ));
    spec.redact(&note)
}
