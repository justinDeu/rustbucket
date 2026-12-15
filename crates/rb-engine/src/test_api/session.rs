//! A session of a test engine: the engine, the scripted provider and the
//! operations `rb.test.session` offers on it.

use super::fakes::{EnvWrapper, FakeBackend};
use super::provider::{Response, Router, request_json, role_name};
use super::{Fakes, SessionOpts};
use crate::CommandEnd;
use crate::OpenOptions;
use crate::bus::SessionBus;
use crate::spec_fixtures::{RecordingHooks, fake_config_in, store_env_key};
use crate::{Engine, SessionRuntime};
use anyhow::{Context, Result, anyhow};
use rb_ipc::{ApprovalDecision, CommandOrigin, ServerEvent};
use rb_schema::hook::HookEvent;
use rb_schema::transcript::{ContentBlock, Role, TranscriptMessage};
use rb_tools::exec::Exec;
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use tokio_util::sync::CancellationToken;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// Which approvals `s:turn` grants.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Approve {
    All,
    None,
    /// The listed tools.
    Tools(Vec<String>),
}

impl Approve {
    fn grants(&self, tool: &str) -> bool {
        match self {
            Approve::All => true,
            Approve::None => false,
            Approve::Tools(tools) => tools.iter().any(|t| t == tool),
        }
    }
}

/// One scripted child of `s:children`.
pub struct ChildSpec {
    pub agent: String,
    pub task: String,
    pub responses: Vec<Response>,
    /// The `output_schema` the spawn asks for: the child must record an
    /// object that matches it through `submit_result`.
    pub output_schema: Option<Value>,
}

/// One payload a plugin sent with `rb.emit`.
struct Emitted {
    session: String,
    plugin: String,
    name: String,
    payload: Value,
}

pub struct TestSession {
    pub engine: Arc<Engine>,
    pub id: String,
    pub workspace: PathBuf,
    router: Arc<Router>,
    hooks: Arc<RecordingHooks>,
    events: Mutex<Vec<ServerEvent>>,
    /// Every payload any session of the engine was sent, in order.
    emitted: Arc<Mutex<Vec<Emitted>>>,
    /// The name of the plugin under test: `s:emitted` is about its payloads.
    plugin: String,
}

/// The name in the manifest of the plugin at `dir`.
fn plugin_name(dir: &Path) -> String {
    std::fs::read_to_string(dir.join("plugin.json"))
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|manifest| manifest.get("name")?.as_str().map(str::to_string))
        .or_else(|| {
            dir.file_name()
                .map(|name| name.to_string_lossy().into_owned())
        })
        .unwrap_or_default()
}

/// The paths a session's engine keeps its files under.
fn dirs_of(base: &Path) -> (PathBuf, PathBuf) {
    (base.join("data"), base.join("config"))
}

fn write(path: &Path, text: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("cannot make {}", parent.display()))?;
    }
    std::fs::write(path, text).with_context(|| format!("cannot write {}", path.display()))
}

/// Run git in `dir` for the `git` option. A fixture, not a process of the
/// engine, so it does not go through `Exec`.
fn git(dir: &Path, args: &[&str]) -> Result<()> {
    let out = std::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env("GIT_AUTHOR_NAME", "spec")
        .env("GIT_AUTHOR_EMAIL", "spec@example.invalid")
        .env("GIT_COMMITTER_NAME", "spec")
        .env("GIT_COMMITTER_EMAIL", "spec@example.invalid")
        .output()
        .context("cannot run git")?;
    if out.status.success() {
        Ok(())
    } else {
        Err(anyhow!(
            "git {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

impl TestSession {
    /// Build an engine on its own directories under `base`, with the plugin
    /// under test loaded as a plugin of the session, and open a session in
    /// `workspace`.
    pub async fn open(
        base: &Path,
        workspace: &Path,
        opts: SessionOpts,
        harness: &super::Harness,
        fakes: &Fakes,
    ) -> Result<Arc<Self>> {
        let (data, config_dir) = dirs_of(base);
        std::fs::create_dir_all(workspace)?;
        for (rel, text) in &opts.files {
            write(&safe_join(workspace, rel)?, text)?;
        }
        if opts.git {
            git(workspace, &["init", "-q"])?;
            git(workspace, &["add", "-A"])?;
            git(
                workspace,
                &["commit", "-q", "--allow-empty", "-m", "initial"],
            )?;
        }
        let mut config = fake_config_in(&config_dir, &["anthropic"]);
        config.paths = crate::config::Paths {
            login_lock_path: data.join("secrets.login.lock"),
            ..crate::config::Paths::new(data.clone(), config_dir.clone())
        };
        config.settings.models_fetch_enabled = false;
        std::fs::create_dir_all(&data)?;
        // The Anthropic entry the session runs on counts as signed in.
        store_env_key(&config.paths, "ANTHROPIC_API_KEY", "test-key");
        let init = opts.init_lua();
        if !init.is_empty() {
            let path = config_dir.join("init.lua");
            let before = std::fs::read_to_string(&path).unwrap_or_default();
            write(&path, &format!("{before}{init}"))?;
        }

        let router = Arc::new(Router::default());
        let hooks = RecordingHooks::new();
        let exec = Exec::with_backend(Arc::new(FakeBackend {
            table: fakes.processes.clone(),
            callbacks: fakes.callbacks.clone(),
        }))
        .with_wrapper(Arc::new(EnvWrapper(fakes.env.clone())));
        let engine = Arc::new(
            Engine::builder(config.paths, config.settings)
                .bundled_plugins(harness.bundled.clone())
                // The plugin under test runs its `service/` half in the
                // engine's daemon VM, as it does in a daemon that loads it.
                .daemon_plugin_dirs(vec![harness.plugin_dir.clone()])
                .image_converter(Arc::new(rb_agent::images::InlineConverter))
                .exec(exec)
                .hooks(hooks.clone())
                .build()?,
        );
        engine.set_provider_for_test(router.clone()).await;
        if let Some(date) = &opts.date {
            engine.set_date_for_test(date);
        }
        if let Some(caps) = opts.model_caps {
            engine.set_model_caps_for_test(caps);
        }
        let emitted: Arc<Mutex<Vec<Emitted>>> = Arc::default();
        {
            let sink = emitted.clone();
            engine.tap_plugin_payloads(Arc::new(move |session, plugin, name, payload| {
                lock(&sink).push(Emitted {
                    session: session.to_string(),
                    plugin: plugin.to_string(),
                    name: name.to_string(),
                    payload: payload.clone(),
                });
            }));
        }

        let cwd = std::fs::canonicalize(workspace)?;
        let mut plugin_dirs = vec![harness.plugin_dir.to_string_lossy().into_owned()];
        for rel in &opts.plugin_dirs {
            plugin_dirs.push(safe_join(&cwd, rel)?.to_string_lossy().into_owned());
        }
        let events = engine
            .open_session_with(
                None,
                "anthropic".to_string(),
                "claude-sonnet-4-5".to_string(),
                cwd.to_string_lossy().into_owned(),
                OpenOptions {
                    plugin_dirs,
                    grants: declared_grants(&harness.plugin_dir),
                    trust_workspace: opts.trust,
                    // A spec that runs in a launch-only mode, or says it
                    // needs them, gets the session unlocked. It starts in
                    // `mode` as any session does.
                    unlocked: opts.dangerous
                        || opts.mode.as_deref()
                            == Some(rb_tools::permissions::registry::DANGEROUS_MODE),
                    ..OpenOptions::default()
                },
            )
            .await?;
        let id = events
            .iter()
            .find_map(|event| match event {
                ServerEvent::SessionOpened { session_id, .. } => Some(session_id.clone()),
                _ => None,
            })
            .ok_or_else(|| anyhow!("the engine did not open a session"))?;
        let session = Arc::new(Self {
            engine,
            id,
            workspace: cwd,
            router,
            hooks,
            events: Mutex::new(events),
            emitted,
            plugin: plugin_name(&harness.plugin_dir),
        });
        // The agent first: its permission mode is where the session starts,
        // and `mode` is where the spec wants it after.
        if let Some(agent) = &opts.agent {
            session
                .engine
                .set_run_options(
                    &session.id,
                    None,
                    None,
                    None,
                    Some(agent.clone()),
                    None,
                    false,
                )
                .await?;
        }
        if let Some(mode) = &opts.mode {
            session.set_mode(mode).await?;
        }
        Ok(session)
    }

    async fn runtime(&self) -> Result<Arc<SessionRuntime>> {
        self.engine
            .get_runtime(&self.id)
            .await
            .ok_or_else(|| anyhow!("the session is closed"))
    }

    async fn transcript(&self) -> Result<Vec<TranscriptMessage>> {
        let handle = self
            .engine
            .get_session(&self.id)
            .await
            .ok_or_else(|| anyhow!("the session is closed"))?;
        let record = handle.lock().await;
        Ok(record.messages.clone())
    }

    /// Run a user turn and answer every approval it asks for as `approve`
    /// says, until the turn ends.
    pub async fn turn(
        &self,
        text: &str,
        responses: Vec<Response>,
        approve: &Approve,
    ) -> Result<Value> {
        let before = self.transcript().await?.len();
        let hooks_before = self.hooks.of("turn.complete").len();
        self.router.script(&self.id, responses);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        let mut asked = self
            .engine
            .clone()
            .send_message(
                &self.id,
                vec![ContentBlock::Text {
                    text: text.to_string(),
                }],
                tx.clone(),
                cancel.clone(),
            )
            .await?;
        // A turn that keeps asking is a script that never ends it.
        for _ in 0..64 {
            let Some(ServerEvent::BatchApprovalRequested { items, .. }) = asked.take() else {
                break;
            };
            let decisions: HashMap<String, ApprovalDecision> = items
                .iter()
                .map(|item| {
                    let decision = if approve.grants(&item.tool_name) {
                        ApprovalDecision::approve_once()
                    } else {
                        ApprovalDecision::deny()
                    };
                    (item.approval_id.clone(), decision)
                })
                .collect();
            let held = self
                .engine
                .held_tools()
                .lock()
                .await
                .remove(&self.id)
                .unwrap_or_default();
            asked = self
                .engine
                .clone()
                .handle_batch_approval(&self.id, decisions, held, tx.clone(), cancel.clone())
                .await?;
        }
        if asked.is_some() {
            return Err(anyhow!("the turn kept asking for approval after 64 rounds"));
        }
        drop(tx);
        {
            let mut events = lock(&self.events);
            while let Ok(event) = rx.try_recv() {
                events.push(event);
            }
        }

        let transcript = self.transcript().await?;
        let new = &transcript[before.min(transcript.len())..];
        let completes = self.hooks.of("turn.complete");
        let last = completes.get(hooks_before..).and_then(<[_]>::last);
        let tool_results: Vec<Value> = new
            .iter()
            .flat_map(|message| message.content.iter())
            .filter(|block| matches!(block, ContentBlock::ToolResult { .. }))
            .map(|block| serde_json::to_value(block).unwrap_or_default())
            .collect();
        Ok(json!({
            "stop_reason": last.and_then(|c| c.get("stop_reason")).cloned().unwrap_or(Value::Null),
            "continuations": last.and_then(|c| c.get("continuations")).cloned().unwrap_or(json!(0)),
            "messages": new.iter().map(message_json).collect::<Vec<_>>(),
            "tool_results": tool_results,
            "notes": notes_of(&transcript, before),
            "unused_responses": self.router.unused(&self.id),
        }))
    }

    /// Run scripted children of this session at once.
    pub async fn children(&self, specs: Vec<ChildSpec>) -> Result<Value> {
        let tasks: Vec<(String, String)> = specs
            .iter()
            .map(|spec| (spec.agent.clone(), spec.task.clone()))
            .collect();
        for spec in &specs {
            self.router.script_child(&spec.task, spec.responses.clone());
        }
        let runs = tasks.iter().zip(&specs).map(|((agent, task), spec)| {
            self.engine
                .clone()
                .spawn_child(rb_agent::agents::SpawnRequest {
                    write_refusals: Default::default(),
                    parent_session_id: self.id.clone(),
                    agent: agent.clone(),
                    task: task.clone(),
                    cwd: self.workspace.clone(),
                    title: None,
                    mode_override: None,
                    provider_override: None,
                    model_override: None,
                    effort: None,
                    surface: rb_schema::session::SpawnSurface::Inline,
                    workspace_roots: Vec::new(),
                    parent_tool_use_id: None,
                    output_schema: spec.output_schema.clone(),
                    isolation: None,
                })
        });
        let results = futures_util::future::join_all(runs).await;
        let mut out = Vec::new();
        for ((agent, task), result) in tasks.iter().zip(results) {
            let result = result.with_context(|| format!("the child {agent} ({task:?})"))?;
            let transcript = match self.engine.get_session(&result.child_session_id).await {
                Some(handle) => handle.lock().await.messages.clone(),
                None => Vec::new(),
            };
            out.push(json!({
                "agent": result.agent,
                "session_id": result.child_session_id,
                "is_error": result.is_error,
                "status": result.status.label(),
                "output": result.output,
                "result": result.result,
                "requests": self
                    .router
                    .requests_of(&result.child_session_id)
                    .iter()
                    .map(request_json)
                    .collect::<Vec<_>>(),
                "notes": notes_of(&transcript, 0),
                "entries": [],
                "emitted": self.emitted_of(&result.child_session_id, None),
            }));
        }
        let unclaimed = self.router.unclaimed();
        if !unclaimed.is_empty() {
            return Err(anyhow!(
                "no child was started with the task {:?}",
                unclaimed[0]
            ));
        }
        Ok(Value::Array(out))
    }

    /// The payloads the plugin under test sent for `session`, oldest first,
    /// of `name` when given.
    fn emitted_of(&self, session: &str, name: Option<&str>) -> Value {
        Value::Array(
            lock(&self.emitted)
                .iter()
                .filter(|e| e.session == session && e.plugin == self.plugin)
                .filter(|e| name.is_none_or(|name| e.name == name))
                .map(|e| e.payload.clone())
                .collect(),
        )
    }

    /// Ask the plugin under test's `rb.rpc.register` handler `method`, as a
    /// client named `spec` would from its UI half. The answer is what the
    /// handler returned. A handler that fails raises its error.
    pub async fn request(&self, method: &str, params: Value) -> Result<Value> {
        self.engine
            .plugin_request(Some(&self.id), "spec", &self.plugin, method, params, None)
            .await
            .map_err(|e| anyhow!("{e}"))
    }

    /// Run the command typed as `line` (a leading `/` is allowed), as a
    /// client of `origin` would, and return what it said. A command that asks
    /// for a turn reports `turn = true`: the spec runs no turn for it. An
    /// error of the command raises.
    pub async fn command(&self, line: &str, origin: CommandOrigin) -> Result<Value> {
        let line = line.trim().trim_start_matches('/');
        let (name, args) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
        let bus = Arc::new(SessionBus::new(&self.id));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let _attached = bus.attach(tx);
        let cancel = CancellationToken::new();
        let end = self
            .engine
            .run_command(&self.id, name, args, origin, &bus, &cancel)
            .await?;
        let mut replies = Vec::new();
        while let Ok(message) = rx.try_recv() {
            for event in message.to_server_events() {
                if let ServerEvent::CommandReply { text, .. } = event {
                    replies.push(text);
                }
            }
        }
        Ok(json!({
            "replies": replies,
            "turn": matches!(end, CommandEnd::Turn(_)),
        }))
    }

    /// The payloads the plugin under test sent for this session.
    pub fn emitted(&self, name: Option<&str>) -> Value {
        self.emitted_of(&self.id, name)
    }

    /// Run the handlers of one event and return their answers in order.
    pub async fn fire(&self, event: &str, mut ctx: Value) -> Result<Value> {
        let event =
            HookEvent::from_name(event).ok_or_else(|| anyhow!("unknown event {event:?}"))?;
        if let Value::Object(map) = &mut ctx {
            map.entry("session_id").or_insert_with(|| json!(self.id));
        }
        let runtime = self.runtime().await?;
        let answers = runtime
            .host
            .fire(event, ctx)
            .await
            .map_err(|e| anyhow!("{e}"))?;
        Ok(Value::Array(answers))
    }

    /// Tell the engine's daemon VM `event` with `ctx` and wait until its
    /// handlers have run. A name that is no daemon event is an error.
    pub async fn daemon_fire(&self, event: &str, ctx: Value) -> Result<()> {
        let event = rb_schema::hook::DaemonEvent::from_name(event).ok_or_else(|| {
            anyhow!(
                "{event:?} is no daemon event. They are {}",
                rb_schema::hook::DaemonEvent::ALL
                    .iter()
                    .map(|e| e.name())
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        })?;
        let vm = self.engine.daemon_vm();
        vm.fire(event, &ctx);
        vm.settle().await;
        Ok(())
    }

    /// Run `source` in the engine's daemon VM, as the user's own code.
    pub async fn daemon_eval(&self, source: &str) -> Result<Value> {
        let vm = self.engine.daemon_vm();
        vm.host().eval(source).await.map_err(|e| anyhow!("{e}"))
    }

    /// Run `source` in the session's VM, as the user's own code, and return
    /// what it returns.
    pub async fn eval(&self, source: &str) -> Result<Value> {
        let runtime = self.runtime().await?;
        runtime.host.eval(source).await.map_err(|e| anyhow!("{e}"))
    }

    /// Script the child a task will start, without starting it: a spec that
    /// spawns from Lua (`rb.spawn.run`) still gets a scripted model.
    pub fn script_child(&self, task: &str, responses: Vec<Response>) {
        self.router.script_child(task, responses);
    }

    pub fn requests(&self) -> Value {
        Value::Array(
            self.router
                .requests_of(&self.id)
                .iter()
                .map(request_json)
                .collect(),
        )
    }

    pub async fn notes(&self) -> Result<Value> {
        Ok(Value::Array(notes_of(&self.transcript().await?, 0)))
    }

    pub fn patches(&self) -> Value {
        Value::Array(
            lock(&self.events)
                .iter()
                .filter_map(|event| match event {
                    ServerEvent::HookPatched {
                        tool_use_id,
                        event,
                        owner,
                        change,
                    } => Some(json!({
                        "tool_use_id": tool_use_id,
                        "event": event,
                        "owner": owner,
                        "change": serde_json::to_value(change).unwrap_or_default(),
                    })),
                    _ => None,
                })
                .collect(),
        )
    }

    /// The tools the model is offered, as the first request of a turn would
    /// list them.
    pub async fn tools(&self) -> Result<Value> {
        let runtime = self.runtime().await?;
        let slot = self.engine.providers.selection(&self.id).await;
        let spawn = rb_agent::agents::SpawnContext::top_level(
            &self.id,
            (&slot.name, &slot.model),
            &runtime.current_mode().await,
            crate::spawn::mode_leniencies(&runtime.engine),
            self.engine.spawns.options(&runtime.host).max_depth as u8,
        );
        let mut tools: Vec<Value> = self
            .engine
            .session_tools(&spawn, &runtime.host, true, &self.engine.tools())
            .iter()
            .map(|(_, tool)| {
                let descriptor = tool.descriptor();
                json!({
                    "name": descriptor.name,
                    "description": descriptor.description,
                    "input_schema": descriptor.input_schema,
                    "category": serde_json::to_value(descriptor.category).unwrap_or_default(),
                    "concurrency": serde_json::to_value(descriptor.concurrency).unwrap_or_default(),
                })
            })
            .collect();
        tools.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
        Ok(Value::Array(tools))
    }

    /// The ids of the command classifiers the session's plugins registered,
    /// sorted.
    pub async fn classifiers(&self) -> Result<Value> {
        let runtime = self.runtime().await?;
        let ids = runtime
            .host
            .registry()
            .lock()
            .map_err(|_| anyhow!("the permission registry is poisoned"))?
            .classifier_ids();
        Ok(json!(ids))
    }

    /// What `AgentsRegistry::validate` says about the agents, team templates
    /// and pipelines the session's plugins registered: `null` when the graph
    /// holds together, else the error.
    pub async fn validate_agents(&self) -> Result<Value> {
        let runtime = self.runtime().await?;
        let agents = runtime.host.agents_registry();
        let registry = agents
            .lock()
            .map_err(|_| anyhow!("the agents registry is poisoned"))?;
        Ok(match registry.validate() {
            Ok(()) => Value::Null,
            Err(error) => json!(error.to_string()),
        })
    }

    pub async fn plugins(&self) -> Result<Value> {
        let infos = self
            .engine
            .session_plugin_infos(&self.id)
            .await
            .ok_or_else(|| anyhow!("the session is closed"))?;
        Ok(serde_json::to_value(infos)?)
    }

    pub async fn diagnostics(&self) -> Result<Value> {
        let infos = self
            .engine
            .session_plugin_infos(&self.id)
            .await
            .ok_or_else(|| anyhow!("the session is closed"))?;
        let all: Vec<_> = infos
            .iter()
            .flat_map(|info| info.diagnostics.iter())
            .collect();
        Ok(serde_json::to_value(all)?)
    }

    pub async fn set_mode(&self, mode: &str) -> Result<()> {
        self.engine
            .set_permission_mode(&self.id, mode.to_string())
            .await
            .map(|_| ())
    }

    /// The report of the session's system prompt, or of the prompt a child
    /// of `agent` gets.
    pub async fn prompt(&self, agent: Option<String>) -> Result<Value> {
        let report = self.engine.prompt_report(&self.id, agent).await?;
        Ok(serde_json::to_value(report)?)
    }

    /// Switch the session's model, as the user does with `/model`, but keep
    /// the scripted provider: the name is not checked against a catalog.
    pub async fn set_model(&self, model: &str) -> Result<()> {
        let (provider, _) = self.engine.session_selection(&self.id).await;
        self.engine
            .select_for_session(
                &self.id,
                crate::providers::ProviderSlot {
                    provider: self.router.clone(),
                    name: provider,
                    model: model.to_string(),
                },
            )
            .await;
        Ok(())
    }

    /// Set the session's reasoning effort, as the user does with `/effort`.
    pub async fn set_effort(&self, effort: &str) -> Result<()> {
        let effort = rb_providers::ReasoningEffort::parse(effort)
            .ok_or_else(|| anyhow!("unknown effort {effort:?}"))?;
        self.engine
            .set_reasoning_effort(&self.id, effort)
            .await
            .map(|_| ())
    }

    /// Tell `context.inject` handlers it is `date` from now on.
    pub fn set_date(&self, date: &str) {
        self.engine.set_date_for_test(date);
    }

    pub async fn reload(&self) -> Result<()> {
        self.engine.reload_permissions(&self.id).await.map(|_| ())
    }

    pub async fn close(&self) -> Result<()> {
        if self.engine.get_runtime(&self.id).await.is_none() {
            return Ok(());
        }
        self.engine.close_session(&self.id).await.map(|_| ())
    }

    pub async fn delete(&self) -> Result<()> {
        self.engine.delete_session(&self.id).await.map(|_| ())
    }
}

/// `rel` under `root`, refusing a path that leaves it.
pub fn safe_join(root: &Path, rel: &str) -> Result<PathBuf> {
    let path = Path::new(rel);
    let mut out = root.to_path_buf();
    for part in path.components() {
        match part {
            std::path::Component::Normal(name) => out.push(name),
            std::path::Component::CurDir => {}
            std::path::Component::RootDir | std::path::Component::Prefix(_) => {
                if let Ok(inside) = path.strip_prefix(root) {
                    return safe_join(root, &inside.to_string_lossy());
                }
                return Err(anyhow!("{rel:?} is not in the test workspace"));
            }
            std::path::Component::ParentDir => {
                return Err(anyhow!("{rel:?} leaves the test workspace"));
            }
        }
    }
    Ok(out)
}

/// A message as `lua-api.md` 21.1 shows it: the role in lower case.
fn message_json(message: &TranscriptMessage) -> Value {
    let mut value = serde_json::to_value(message).unwrap_or_default();
    if let Some(map) = value.as_object_mut() {
        map.insert("role".into(), json!(role_name(message.role)));
    }
    value
}

/// The notes of the messages from `from` on, in delivery order.
fn notes_of(transcript: &[TranscriptMessage], from: usize) -> Vec<Value> {
    let mut out = Vec::new();
    for (index, message) in transcript.iter().enumerate().skip(from) {
        if message.role != Role::Note {
            continue;
        }
        for block in &message.content {
            if let ContentBlock::Reminder {
                source,
                kind,
                key,
                text,
                attach,
                lifetime,
                untrusted,
                ..
            } = block
            {
                let mut note = Map::new();
                note.insert("source".into(), json!(source));
                note.insert("kind".into(), json!(kind));
                note.insert("key".into(), json!(key));
                note.insert("text".into(), json!(text));
                if let Some(attach) = attach {
                    note.insert("attach".into(), json!(attach));
                }
                note.insert(
                    "lifetime".into(),
                    serde_json::to_value(lifetime).unwrap_or_default(),
                );
                note.insert("untrusted".into(), json!(untrusted));
                note.insert("message_index".into(), json!(index + 1));
                out.push(Value::Object(note));
            }
        }
    }
    out
}

/// The grants the plugin under test asks for, as a headless run's `--grant`
/// specs. Whoever runs a plugin's specs runs its code, and there is no one to
/// answer the question a session would ask.
fn declared_grants(plugin_dir: &Path) -> Vec<String> {
    use crate::plugins::Manifest;
    use rb_schema::plugin::GrantKind;
    let Ok(text) = std::fs::read_to_string(plugin_dir.join("plugin.json")) else {
        return Vec::new();
    };
    let dir_name = plugin_dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let Ok(manifest) = Manifest::parse(&text, &dir_name) else {
        return Vec::new();
    };
    let mut specs = Vec::new();
    for kind in GrantKind::ALL {
        let key = kind.key();
        if kind.takes_ids() {
            for id in manifest.grants.ids(kind) {
                specs.push(format!("{}:{key}:{id}", manifest.name));
            }
        } else if manifest.grants.has_switch(kind) {
            specs.push(format!("{}:{key}", manifest.name));
        }
    }
    specs
}
