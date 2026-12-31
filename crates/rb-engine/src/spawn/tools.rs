//! The spawn tools a session gets: `spawn`, which a top-level session may
//! also point at the background, `spawn_cancel`, and `wait`, the one wait
//! every session runs on what is addressed to it. Each is a `Tool` the
//! engine builds for the session. It reads where the session sits in the
//! agent tree from its call's state and never locks the session.

use super::{EndedRun, Launch, RunView, SpawnService};
use crate::{Engine, script::LuaHost};
use rb_agent::agents::{
    AgentContext, AgentDefinition, SPAWN_TOOL_NAME, SpawnContext, SpawnRequest, ToolCapability,
};
use rb_schema::model::ReasoningEffort;
use rb_schema::session::WorkspaceRoot;
use rb_tools::{
    Concurrency, ToolCategory, ToolContext, ToolDescriptor, ToolOutput, ToolPermissionSpec,
};
use rb_tools::{Tool, ToolSet};
use std::sync::Arc;
use std::time::Duration;

pub(crate) const SPAWN_CANCEL_TOOL_NAME: &str = "spawn_cancel";
pub(crate) const WAIT_TOOL_NAME: &str = "wait";

/// How long `wait` waits when the call names no timeout.
const WAIT_DEFAULT_MS: u64 = 600_000;
/// The longest `wait` waits.
const WAIT_MAX_MS: u64 = 3_600_000;
/// How long `spawn_cancel` waits for the children it stopped to wind down.
const CANCEL_GRACE: Duration = Duration::from_secs(10);

/// The "Available agents" paragraph of the spawn tool descriptions: one
/// `- name: description` line per agent, so the model can pick one without
/// guessing names.
pub(crate) fn available_agents_section(agents: &[AgentDefinition]) -> String {
    if agents.is_empty() {
        return "No agents are registered.".to_string();
    }
    let mut section = String::from("Available agents:");
    if agents.iter().any(|agent| agent.name == "general") {
        section.push_str(" Omit agent for general work. Choose a specialist only when the user requests that role or restriction. Do not add a planning step by default.");
    }
    section.push_str(
        " Tool access below is subject to parent visibility, permissions and session availability.",
    );
    for agent in agents {
        let description = agent
            .description
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let tools = match &agent.tools {
            _ if agent.context == AgentContext::Fork => "inherits parent context and tools".into(),
            ToolCapability::All => "all child tools including use_skill".into(),
            ToolCapability::None => "none".into(),
            ToolCapability::Named { names } => names.join(", "),
        };
        section.push_str(&format!(
            "\n- {}: {description} Tools: {tools}.",
            agent.name
        ));
    }
    section
}

fn permission(category: ToolCategory) -> ToolPermissionSpec {
    ToolPermissionSpec {
        category,
        params: vec![],
    }
}

/// The input schema of `spawn`. Only the tool of a top-level session
/// documents `background`, the one field a child may not use.
fn spawn_schema(background: bool, project_worktrees: bool) -> serde_json::Value {
    let mut schema = serde_json::json!({
        "type": "object",
        "properties": {
            "agent": { "type": "string", "description": "Optional role. Defaults to general for new tasks. If general is unavailable, choose a listed agent. Put model names in model." },
            "task": {
                "type": "string",
                "description": "All the child sees: include the context it needs"
            },
            "title": { "type": "string", "description": "Optional short user-facing focus for this run (no secrets)" },
            "mode": {
                "type": "string",
                "description": "Omit to inherit permissions. Set only when a stricter mode is required."
            },
            "provider": { "type": "string", "description": "Exact provider for a user-requested model" },
            "model": { "type": "string", "description": "Exact model slug, @alias or configured automatic tier. Omit for defaults." },
            "effort": {
                "type": "string",
                "enum": ReasoningEffort::ALL,
                "description": "Reasoning level for a task agent, subject to the model's limits. \
                 Omit for the agent's default or the parent's choice. A resume keeps the saved \
                 effort unless changed. Forks always use the parent's settings."
            },
            "resume": {
                "type": "string",
                "description": "spawn_id or alias of a finished child to run another turn \
                 of, with its history. Agent, effort and output_schema carry over unless given"
            },
            "output_schema": {
                "type": "object",
                "description": "JSON Schema (no $ref or anyOf) for the child's result: it \
                 answers through submit_result, and the reply's result field holds the object"
            },
            "isolation": {
                "type": "string",
                "enum": ["shared", "worktree"],
                "description": "shared (default): work in the parent's tree. worktree: work in \
                 a private copy, and the reply's `changes` lists its edits. The agent's own \
                 setting stands unless given here"
            }
        },
        "required": ["task"]
    });
    if project_worktrees {
        schema["properties"]["isolation"] = serde_json::json!({
            "type": "string",
            "enum": ["shared", "worktree", "project_worktree"],
            "description": "shared (default) works in the parent. worktree uses a private snapshot \
             for spawn_apply. project_worktree creates a new Git branch from committed HEAD at \
             the project root, excluding uncommitted files. Use Git or an MR for that branch. \
             The agent's own setting stands unless given here."
        });
    }
    if background {
        schema["properties"]["background"] = serde_json::json!({
            "type": "boolean",
            "description": "Omit for the session default (true interactively, false in headless runs). True returns immediately with a later completion notice. False waits until completion or input."
        });
    }
    schema
}

pub(super) fn spawn_descriptor(
    agents: &[AgentDefinition],
    background: bool,
    project_worktrees: bool,
) -> ToolDescriptor {
    let description = if background {
        format!(
            "Omit background to use the session default. Interactive sessions launch in the \
             background by default. Launch independent work together, keep working and respond \
             to the user. Background calls return {{spawn_id, alias, status: \"running\"}} immediately \
             and deliver a completion notice. Do not poll. Use wait or background: false only \
             when progress depends on the result. Headless runs default to foreground and stop \
             unfinished children on exit. With output_schema, read the result field when the run ends.\n\n{}",
            available_agents_section(agents)
        )
    } else {
        format!(
            "Run a child agent on a focused sub-task and return its final text. Several \
             spawn calls in one reply run at once. With output_schema, read the reply's \
             result, not the prose; status is \"failed\" when the child recorded none.\n\n{}",
            available_agents_section(agents)
        )
    };
    ToolDescriptor {
        name: SPAWN_TOOL_NAME.to_string(),
        description,
        input_schema: spawn_schema(background, project_worktrees),
        category: ToolCategory::Execute,
        // `rb.permissions.register_rule({ when = { tool = "spawn" } })` matches it.
        permission: permission(ToolCategory::Execute),
        concurrency: Concurrency::Shared,
    }
}

fn spawn_cancel_descriptor() -> ToolDescriptor {
    ToolDescriptor {
        name: SPAWN_CANCEL_TOOL_NAME.to_string(),
        description: "Stop background children and return each one's status and output so \
             far. `ids` takes run ids or aliases."
            .to_string(),
        input_schema: serde_json::json!({
            "type": "object",
            "properties": {
                "ids": { "type": "array", "items": { "type": "string" } }
            },
            "required": ["ids"]
        }),
        category: ToolCategory::Execute,
        permission: permission(ToolCategory::Execute),
        concurrency: Concurrency::Exclusive,
    }
}

fn wait_descriptor() -> ToolDescriptor {
    ToolDescriptor {
        name: WAIT_TOOL_NAME.to_string(),
        description: "Wait only when progress depends on the result. Do independent work first. \
             Wait until a watched background child ends, a message arrives, \
             the user sends input or a job or monitor ends; returns why. `ids`: run ids \
             or aliases (default: all running). `until`: \"any\" or \"all\" (a message, \
             the user's input or the end of a job or monitor you started ends it either \
             way; a message queued for after this turn also ends the turn). `timeout_ms`: 0 looks once, default 600000."
            .to_string(),
        input_schema: serde_json::json!({
            "type": "object",
            "properties": {
                "ids": { "type": "array", "items": { "type": "string" } },
                "until": { "type": "string", "enum": ["any", "all"] },
                "timeout_ms": { "type": "integer", "minimum": 0 }
            }
        }),
        category: ToolCategory::Read,
        permission: permission(ToolCategory::Read),
        concurrency: Concurrency::Exclusive,
    }
}

/// The session's place in the agent tree, from the call's state.
fn context_of(ctx: &ToolContext) -> std::result::Result<&SpawnContext, ToolOutput> {
    ctx.state
        .get::<SpawnContext>()
        .ok_or_else(|| ToolOutput::error("spawning agents is not available in this session"))
}

fn effort_of(
    input: &serde_json::Value,
) -> std::result::Result<Option<ReasoningEffort>, ToolOutput> {
    input
        .get("effort")
        .map(|value| {
            value
                .as_str()
                .and_then(ReasoningEffort::parse)
                .ok_or_else(|| {
                    ToolOutput::error("spawn: effort must be off, low, medium, high, xhigh or max")
                })
        })
        .transpose()
}

/// A resume ask from a call's input: the `resume` value names the child,
/// the rest is what the run replaces. Fields a resume does not take are
/// refused, not dropped.
fn resume_ask(
    resume: &serde_json::Value,
    input: &serde_json::Value,
    ctx: &ToolContext,
) -> std::result::Result<super::ResumeAsk, ToolOutput> {
    let Some(name) = resume.as_str() else {
        return Err(ToolOutput::error(
            "spawn: resume must be a string, the child's spawn_id or alias",
        ));
    };
    if name.trim().is_empty() {
        return Err(ToolOutput::error("spawn: resume names no child"));
    }
    let text = |key: &str| input.get(key).and_then(|v| v.as_str()).map(String::from);
    for refused in ["title", "mode", "provider", "model", "isolation"] {
        if input.get(refused).is_some() {
            return Err(ToolOutput::error(format!(
                "spawn: a resume takes task, agent, effort and output_schema, not {refused}"
            )));
        }
    }
    let output_schema = match input.get("output_schema") {
        None => None,
        Some(schema @ serde_json::Value::Object(_)) => Some(schema.clone()),
        Some(_) => {
            return Err(ToolOutput::error(
                "spawn: output_schema must be an object, a JSON Schema",
            ));
        }
    };
    Ok(super::ResumeAsk {
        name: name.to_string(),
        task: text("task")
            .ok_or_else(|| ToolOutput::error("spawn with resume requires {\"task\": \"...\"}"))?,
        agent: text("agent"),
        effort: effort_of(input)?,
        output_schema,
        workspace_roots: workspace_roots(ctx),
        write_refusals: write_refusals(ctx),
        refuse_owner_stopped: true,
    })
}

/// A spawn request from a call's input.
fn request_of(
    input: &serde_json::Value,
    ctx: &ToolContext,
    parent: &SpawnContext,
) -> std::result::Result<SpawnRequest, ToolOutput> {
    let text = |key: &str| input.get(key).and_then(|v| v.as_str()).map(String::from);
    let agent = match input.get("agent") {
        None | Some(serde_json::Value::Null) => "general".to_owned(),
        Some(serde_json::Value::String(name)) => name.clone(),
        Some(_) => return Err(ToolOutput::error("spawn: agent must be a role name")),
    };
    let task =
        text("task").ok_or_else(|| ToolOutput::error("spawn requires {\"task\": \"...\"}"))?;
    let output_schema = match input.get("output_schema") {
        None => None,
        Some(schema @ serde_json::Value::Object(_)) => Some(schema.clone()),
        Some(_) => {
            return Err(ToolOutput::error(
                "spawn: output_schema must be an object, a JSON Schema",
            ));
        }
    };
    let isolation = input
        .get("isolation")
        .map(|word| serde_json::from_value::<rb_schema::session::SpawnIsolation>(word.clone()))
        .transpose()
        .map_err(|_| {
            ToolOutput::error("spawn: isolation must be shared, worktree or project_worktree")
        })?;
    Ok(SpawnRequest {
        parent_session_id: parent.session_id.clone(),
        agent,
        task,
        title: text("title"),
        cwd: ctx.cwd.clone(),
        mode_override: text("mode"),
        provider_override: text("provider"),
        model_override: text("model"),
        effort: effort_of(input)?,
        surface: rb_agent::agents::SpawnSurface::Inline,
        workspace_roots: workspace_roots(ctx),
        parent_tool_use_id: Some(ctx.tool_use_id.clone()),
        output_schema,
        isolation,
        write_refusals: write_refusals(ctx),
    })
}

/// The directories besides its cwd the child starts with: the parent's
/// workspace roots as the call sees them.
fn workspace_roots(ctx: &ToolContext) -> Vec<WorkspaceRoot> {
    ctx.state
        .get::<SessionRoots>()
        .map(|roots| roots.0.clone())
        .unwrap_or_default()
}

/// The write refusal zones the parent holds: an isolated child's
/// descendants inherit them, whatever their own isolation.
fn write_refusals(ctx: &ToolContext) -> rb_tools::scope::WriteRefusals {
    ctx.state
        .get::<rb_tools::scope::WriteRefusals>()
        .cloned()
        .unwrap_or_default()
}

/// The session's workspace roots when its turn started, for the children it
/// spawns. The engine puts it in the turn's tool state.
#[derive(Clone, Debug, Default)]
pub(crate) struct SessionRoots(pub(crate) Vec<WorkspaceRoot>);

/// The cap a spawn result's `output` is cut to: the turn's
/// `rb.opt.tools.max_result_chars`. The engine puts it in the turn's tool
/// state; zero is no cap.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct SpawnResultCap(pub usize);

fn cap_of(ctx: &ToolContext) -> usize {
    ctx.state.get::<SpawnResultCap>().map_or(0, |cap| cap.0)
}

/// The `ids` of a call's input: spawn ids or aliases, resolved among the
/// children the call's own session started.
fn ids_of(
    spawns: &SpawnService,
    input: &serde_json::Value,
    tool: &str,
    ctx: &ToolContext,
) -> std::result::Result<Vec<String>, ToolOutput> {
    let Some(serde_json::Value::Array(ids)) = input.get("ids") else {
        return Err(ToolOutput::error(format!(
            "{tool} requires {{\"ids\": [\"spawn_id or alias\", ...]}}"
        )));
    };
    let names = ids
        .iter()
        .map(|id| {
            id.as_str()
                .map(String::from)
                .ok_or_else(|| ToolOutput::error(format!("{tool}: ids must be strings")))
        })
        .collect::<std::result::Result<Vec<_>, _>>()?;
    names
        .into_iter()
        .map(|name| {
            spawns
                .resolve_child(&ctx.session_id, &name)
                .map_err(|e| ToolOutput::error(e.to_string()))
        })
        .collect()
}

/// Starts a child agent: in the foreground it waits for, in the background it
/// only starts.
pub(crate) struct SpawnTool {
    engine: Arc<Engine>,
    descriptor: ToolDescriptor,
    /// Whether the call may pass `background`: only a top-level session's
    /// model may start a child that outlives its turn.
    allow_background: bool,
}

#[async_trait::async_trait]
impl Tool for SpawnTool {
    fn descriptor(&self) -> &ToolDescriptor {
        &self.descriptor
    }

    async fn run(&self, input: serde_json::Value, ctx: &ToolContext) -> ToolOutput {
        let parent = match context_of(ctx) {
            Ok(parent) => parent,
            Err(output) => return output,
        };
        let independent = self.allow_background && !parent.fork && parent.depth == 0;
        let background = match input.get("background") {
            // The input owner sets the lifetime of a one-shot run. An
            // attached viewer must not change the session's default.
            None | Some(serde_json::Value::Null) => {
                independent
                    && !self
                        .engine
                        .get_bus(&parent.session_id)
                        .await
                        .and_then(|bus| bus.input_owner().and_then(|id| bus.client_info(id)))
                        .is_some_and(|owner| owner.kind == rb_ipc::ClientKind::Headless)
            }
            Some(serde_json::Value::Bool(value)) => *value,
            Some(_) => return ToolOutput::error("spawn: background must be a boolean"),
        };
        if background && !independent && !parent.fork {
            return ToolOutput::error(
                "only the top-level session may start a background child: drop \"background\"",
            );
        }
        // The fork's tool list is its parent's, so `background` and the
        // waiting calls stay in it and fail here instead: removing them
        // would change the tool definitions of every request.
        if background && parent.fork {
            return ToolOutput::error(
                "spawn with background is not available in a fork: run the child in the \
                 foreground, or do the work yourself",
            );
        }
        let turn = ctx.cancel.clone().unwrap_or_default();
        if turn.is_cancelled() {
            return ToolOutput::error("spawn: the turn was cancelled before launch");
        }
        let engine = self.engine.clone();
        let operation = match engine.admit_operation() {
            Ok(guard) => guard,
            Err(e) => return ToolOutput::error(format!("spawn failed: {e:#}")),
        };
        let (mut plan, prepared) = if let Some(resume) = input.get("resume") {
            let ask = match resume_ask(resume, &input, ctx) {
                Ok(ask) => ask,
                Err(output) => return output,
            };
            match engine.prepare_resume(parent, &ask).await {
                Ok(start) => start,
                Err(e) => return ToolOutput::error(format!("resume failed: {e:#}")),
            }
        } else {
            let request = match request_of(&input, ctx, parent) {
                Ok(request) => request,
                Err(output) => return output,
            };
            match engine.prepare_spawn(parent, &request, None).await {
                Ok(start) => start,
                Err(e)
                    if independent
                        && matches!(
                            e.downcast_ref::<rb_agent::agents::SpawnRefusal>(),
                            Some(rb_agent::agents::SpawnRefusal::UnknownAgent { .. })
                        ) =>
                {
                    return ToolOutput::error(format!(
                        "spawn failed: {e:#} If {:?} names a model, search list_models, choose a registered role for agent and pass provider and model separately.",
                        request.agent
                    ));
                }
                Err(e) => return ToolOutput::error(format!("spawn failed: {e:#}")),
            }
        };
        plan.parent_tool_use_id = Some(ctx.tool_use_id.clone());
        let launch = if independent {
            engine
                .start_independent_run(plan, prepared, operation, (!background).then_some(&turn))
                .await
        } else {
            // Nested sessions cannot outlive their parent or receive a later wake.
            let id = plan.child_session_id.clone();
            let outcome = engine
                .run_child(plan, prepared, turn.child_token(), false)
                .await;
            Launch::Finished { id, outcome }
        };
        match launch {
            Launch::Running { id, alias, queued } => {
                let output = ToolOutput::ok(
                    serde_json::json!({ "spawn_id": id, "alias": alias, "status": "running" })
                        .to_string(),
                );
                if queued {
                    output.stopping_turn()
                } else {
                    output
                }
            }
            Launch::Finished { id, outcome } => ToolOutput {
                text: outcome.payload(&id, cap_of(ctx)).to_string(),
                is_error: outcome.is_error(),
                display: None,
                images: Vec::new(),
                stop_turn: false,
                park: false,
            },
        }
    }
}

/// Stops background spawns.
pub(crate) struct SpawnCancelTool {
    engine: Arc<Engine>,
    descriptor: ToolDescriptor,
}

#[async_trait::async_trait]
impl Tool for SpawnCancelTool {
    fn descriptor(&self) -> &ToolDescriptor {
        &self.descriptor
    }

    async fn run(&self, input: serde_json::Value, ctx: &ToolContext) -> ToolOutput {
        let spawns = &self.engine.spawns;
        let ids = match ids_of(spawns, &input, SPAWN_CANCEL_TOOL_NAME, ctx) {
            Ok(ids) => ids,
            Err(output) => return output,
        };
        for id in ids.iter() {
            if spawns.cancel(&ctx.session_id, id).is_none() {
                return ToolOutput::error(format!("unknown spawn_id: {id}"));
            }
        }
        // A cancelled child winds down within moments; report how it ended
        // rather than that it was asked to.
        let views = match spawns
            .wait(&ctx.session_id, &ids, CANCEL_GRACE, ctx.cancel.as_ref())
            .await
        {
            Ok(views) => views,
            Err(message) => return ToolOutput::error(message),
        };
        for view in views.iter().filter(|view| view.outcome.is_some()) {
            spawns.claim_report(&view.id);
        }
        ToolOutput::ok(runs_payload(&views, cap_of(ctx)).to_string())
    }
}

/// One watched child at one pass of the wait loop: its run-table view, or
/// the roster's record of a run that ended and left the table.
struct Watched {
    view: Option<RunView>,
    ended: Option<EndedRun>,
}

impl Watched {
    fn ended(&self) -> bool {
        self.view
            .as_ref()
            .is_some_and(|view| view.outcome.is_some())
            || self.ended.is_some()
    }

    /// Whether the model has not heard of the end: no notice, no tool
    /// result that claimed it.
    fn unreported(&self) -> bool {
        match &self.view {
            Some(view) => view.outcome.is_some() && !view.reported,
            None => self.ended(),
        }
    }

    /// The `child_finished` entry of this run's end, for the reply's
    /// `events`.
    fn finish_event(&self, id: &str) -> serde_json::Value {
        let (alias, status) = self.alias_and_status();
        serde_json::json!({
            "kind": "child_finished",
            "spawn_id": id,
            "alias": alias,
            "status": status,
        })
    }

    /// The run's alias and status label. A run that left the table and has
    /// no ended row yet is in the instant before its end is recorded: it
    /// still runs.
    fn alias_and_status(&self) -> (String, &str) {
        if let Some(view) = &self.view {
            let status = view
                .outcome
                .as_ref()
                .map_or("running", |outcome| outcome.status.label());
            return (view.alias.clone(), status);
        }
        match &self.ended {
            Some(ended) => (ended.alias.clone(), ended.status),
            None => (String::new(), "running"),
        }
    }

    /// The run as the reply's `spawns` reports it.
    fn payload(&self, id: &str, cap: usize) -> serde_json::Value {
        if let Some(view) = &self.view {
            return view.payload(cap);
        }
        let (alias, status) = self.alias_and_status();
        match &self.ended {
            Some(ended) => serde_json::json!({
                "spawn_id": id,
                "alias": alias,
                "agent": ended.agent,
                "status": status,
                "is_error": ended.is_error,
                "elapsed_seconds": ended.elapsed_seconds,
                "output": rb_agent::inject::guard_child_text(
                    &ended.output,
                    "a child agent",
                    None,
                ),
            }),
            None => serde_json::json!({
                "spawn_id": id,
                "alias": alias,
                "status": status,
                "is_error": false,
                "elapsed_seconds": 0,
                "output": "",
            }),
        }
    }
}

/// Whether a note that asked for a wake ends a wait: with `until = all`,
/// only the end of a job or a monitor the session started; else any note
/// but a child's end, which has its own reason.
fn note_ends_wait(note: &rb_schema::hook::Note, until_all: bool) -> bool {
    if until_all {
        note.source == "core" && matches!(note.spec.kind.as_deref(), Some("job" | "monitor"))
    } else {
        note.spec.kind.as_deref() != Some("agent")
    }
}

/// Waits for what the session should hear next: a watched child that ended,
/// a delegation message, the user's input, a note that asked to wake the
/// session (a job or a monitor ended), or the timeout. Any session may
/// wait on its own children and on what is addressed to itself; the timeout
/// bounds every wait, so no session deadlocks in one.
///
/// The wait holds no list of events. It watches the session's news epoch,
/// which every store moves when it takes news, and reads the truth from the
/// stores each time it moves: the run table and its roster, the delegation
/// messages, the input queue and the note queue.
pub(crate) struct WaitTool {
    engine: Arc<Engine>,
    descriptor: ToolDescriptor,
}

#[async_trait::async_trait]
impl Tool for WaitTool {
    fn descriptor(&self) -> &ToolDescriptor {
        &self.descriptor
    }

    async fn run(&self, input: serde_json::Value, ctx: &ToolContext) -> ToolOutput {
        // The fork's tool list is its parent's, so the tool stays in it and
        // fails here instead.
        if ctx
            .state
            .get::<SpawnContext>()
            .is_some_and(|parent| parent.fork)
        {
            return ToolOutput::error(
                "wait is not available in a fork: finish your task and reply with your \
                 result",
            );
        }
        let spawns = &self.engine.spawns;
        // Watched from before the first look: news that comes while a pass
        // reads the stores moves the epoch past what the pass marked seen.
        let mut news = self.engine.inbox.subscribe(&ctx.session_id);
        // What this wait watches: the ids the call named, resolved among the
        // session's own children, or every background child whose end the
        // model has not heard.
        let watched: Vec<String> = match input.get("ids") {
            None | Some(serde_json::Value::Null) => spawns.watch_background(&ctx.session_id),
            Some(serde_json::Value::Array(_)) => {
                match ids_of(spawns, &input, WAIT_TOOL_NAME, ctx) {
                    Ok(ids) => ids,
                    Err(output) => return output,
                }
            }
            Some(_) => {
                return ToolOutput::error("wait: ids must be a list of spawn_ids or aliases");
            }
        };
        let until_all = match input.get("until") {
            None | Some(serde_json::Value::Null) => false,
            Some(value) => match value.as_str() {
                Some("all") => true,
                Some("any") => false,
                Some(other) => {
                    return ToolOutput::error(format!(
                        "wait: until must be \"any\" or \"all\", not {other:?}"
                    ));
                }
                None => return ToolOutput::error("wait: until must be \"any\" or \"all\""),
            },
        };
        let timeout_ms = input
            .get("timeout_ms")
            .and_then(|value| value.as_u64())
            .unwrap_or(WAIT_DEFAULT_MS)
            .min(WAIT_MAX_MS);
        // The roster keeps the rows of the runs this wait watches, so a run
        // that left the table is still read here however many others end.
        let _pinned = spawns.pin(&watched);
        let queue = self.engine.session_queue(&ctx.session_id).await;
        let notes = self.engine.inject_queue(&ctx.session_id);
        let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
        // A zero timeout never sleeps: one look at the state, the answer.
        let mut expired = timeout_ms == 0;
        // False once the session's news ended: it closed.
        let mut listening = true;
        loop {
            news.borrow_and_update();
            // A paused child sends no completion notice. Release its waiter
            // without claiming results or reporting a child as finished.
            if self.engine.swap_draining() {
                let reply = ToolOutput::ok(
                    serde_json::json!({
                        "reason": "restart", "events": [], "spawns": [],
                        "still_running": spawns.running_background(&ctx.session_id).len(),
                    })
                    .to_string(),
                );
                return if self.engine.spawns.is_child_session(&ctx.session_id) {
                    reply
                } else {
                    reply.stopping_turn()
                };
            }
            let states: Vec<Watched> = watched
                .iter()
                .map(|id| Watched {
                    view: spawns.view(id),
                    ended: spawns.ended_elsewhere(id),
                })
                .collect();
            let children: Vec<serde_json::Value> = watched
                .iter()
                .zip(&states)
                .filter(|(_, state)| state.unreported())
                .map(|(id, state)| state.finish_event(id))
                .collect();
            let all_ended = !states.is_empty() && states.iter().all(|state| state.ended());
            let messages = spawns.actionable_messages(&ctx.session_id);
            // The end of a child has its own reason above, and `until` decides
            // when it ends the wait.
            let wake_notes = notes.has_wake_note(|note| note_ends_wait(note, until_all));
            let (reason, reply_events): (&str, Vec<serde_json::Value>) =
                if !until_all && !children.is_empty() {
                    ("child_finished", children)
                } else if until_all && all_ended {
                    ("all_finished", children)
                } else if !messages.is_empty() {
                    (
                        "message",
                        messages
                            .into_iter()
                            .map(|(from, action_id)| {
                                serde_json::json!({
                                    "kind": "message",
                                    "from": from,
                                    "action_id": action_id,
                                })
                            })
                            .collect(),
                    )
                } else if queue.has_steers() {
                    ("steer", vec![serde_json::json!({ "kind": "steer" })])
                } else if queue.has_queued() {
                    // A message waits for this turn to end, and stays queued
                    // until it does: the reply ends the turn (below), so the
                    // message runs next and no later wait can answer it again.
                    ("queued", vec![serde_json::json!({ "kind": "queued" })])
                } else if wake_notes {
                    // A job or a monitor ended, or a note asked for a wake.
                    // The next request carries it.
                    ("notice", vec![serde_json::json!({ "kind": "notice" })])
                } else if expired {
                    (
                        if watched.is_empty() {
                            "nothing_running"
                        } else {
                            "timeout"
                        },
                        Vec::new(),
                    )
                } else {
                    // Nothing yet. Wait for news, the deadline, or the turn's
                    // end.
                    let cancelled = async {
                        match ctx.cancel.as_ref() {
                            Some(token) => token.cancelled().await,
                            None => std::future::pending().await,
                        }
                    };
                    let changed = async {
                        if !listening || news.changed().await.is_err() {
                            listening = false;
                            std::future::pending::<()>().await;
                        }
                    };
                    tokio::select! {
                        () = changed => {}
                        () = self.engine.lifecycle.wait_draining() => {}
                        () = tokio::time::sleep_until(deadline) => expired = true,
                        () = cancelled => {
                            return ToolOutput::error("wait: the turn was cancelled")
                        }
                    }
                    continue;
                };
            // The reply reports every watched run, so each end it carries is
            // the model's to hear once: the notice none of them repeats.
            let cap = cap_of(ctx);
            let payloads: Vec<serde_json::Value> = watched
                .iter()
                .zip(&states)
                .map(|(id, state)| state.payload(id, cap))
                .collect();
            let still_running = states.iter().filter(|state| !state.ended()).count();
            for (id, state) in watched.iter().zip(&states) {
                if state.ended() {
                    spawns.claim_report(id);
                }
            }
            let output = ToolOutput::ok(
                serde_json::json!({
                    "reason": reason,
                    "events": reply_events,
                    "spawns": payloads,
                    "still_running": still_running,
                })
                .to_string(),
            );
            // The turn ends on a queued message whatever the model would do
            // next. A run still going wakes the session when it ends.
            return if reason == "queued" {
                output.stopping_turn()
            } else {
                output
            };
        }
    }
}

/// Several runs as one result: each one's payload, and how many are still
/// running.
fn runs_payload(views: &[RunView], cap: usize) -> serde_json::Value {
    serde_json::json!({
        "spawns": views.iter().map(|view| view.payload(cap)).collect::<Vec<_>>(),
        "still_running": views.iter().filter(|view| view.outcome.is_none()).count(),
    })
}

impl Engine {
    /// The tools a session runs with: `base` (the built-in ones and those of
    /// the tree's MCP servers), plus the ones the engine serves for it, with
    /// what the session's scripts and plugin files defined on top: a script's
    /// tool replaces one of its name and `rb.tools.disable` takes out an
    /// engine tool as it does a built-in one. A session that may start agents
    /// gets `spawn`, which only a top-level session's model may point at the
    /// background.
    /// Every session gets `wait`: it waits on the session's own children and
    /// on what is addressed to it, so no session is too lowly to be told of
    /// either. Shell jobs belong to the calling session. Only a top-level
    /// session gets `spawn_cancel` and the monitor tools.
    pub(crate) fn session_tools(
        self: &Arc<Self>,
        context: &SpawnContext,
        host: &LuaHost,
        lead: bool,
        base: &ToolSet,
    ) -> ToolSet {
        let mut extra: Vec<Arc<dyn Tool>> = super::messaging::tools(self);
        extra.push(Arc::new(WaitTool {
            engine: self.clone(),
            descriptor: wait_descriptor(),
        }));
        extra.extend(crate::jobs::job_tools());
        // The model's `ask`: a child agent's question goes to the top-level
        // session's clients, so every session has it. It ships on by
        // default (`rb.opt.tools.ask.enabled`).
        if host.ask_tool_enabled() {
            extra.push(Arc::new(crate::ask::AskTool::new(self.clone())));
        }
        if host.web_search_enabled() {
            extra.push(Arc::new(rb_tools::web_search::WebSearchTool::default()));
        }
        // Existing children remain readable when spawning has been disabled.
        if !context.fork && (lead || context.can_spawn()) {
            extra.push(Arc::new(super::transcript::TranscriptTool::new(
                self.clone(),
            )));
        }
        if context.can_spawn() {
            let agents = {
                let registry = host.agents_registry();
                let registry = registry.lock().unwrap_or_else(|e| e.into_inner());
                context.spawnable(&registry)
            };
            let mut descriptor = spawn_descriptor(
                &agents,
                lead,
                self.spawns.options(host).isolation.project_worktrees,
            );
            descriptor
                .description
                .push_str(&super::routing::guidance(&host.model_options(), lead));
            descriptor.description.push_str(
                "\nUse agent_transcript(spawn_id) at any time to inspect a child's work, even while it runs.",
            );
            extra.push(Arc::new(SpawnTool {
                engine: self.clone(),
                descriptor,
                allow_background: lead,
            }));
            // Applying an isolated child's changes writes the parent's own
            // workspace, so it rides the same gate a file write does
            // (category write) and refuses each path a file tool would
            // have asked about.
            extra.push(Arc::new(super::apply::SpawnApplyTool {
                engine: self.clone(),
                descriptor: super::apply::spawn_apply_descriptor(),
            }));
            if lead {
                extra.push(Arc::new(super::list_models::ListModelsTool::new(
                    self.clone(),
                )));
                extra.push(Arc::new(SpawnCancelTool {
                    engine: self.clone(),
                    descriptor: spawn_cancel_descriptor(),
                }));
            }
        }
        if lead {
            extra.extend(self.host_tools.iter().cloned());
            // A session the owner gave self-dev rights moves its daemon with
            // `selfdev_reload`. A fork lists its parent's tools; the call
            // checks the rights of the session that makes it.
            if self.sessions.selfdev(&context.root_session_id).is_some() {
                extra.push(Arc::new(crate::development::reload::ReloadTool::new(
                    self.clone(),
                )));
            }
            extra.push(crate::loops::cancel_tool(self));
            extra.push(crate::peers::sessions_tool(self));
            extra.extend(crate::jobs::monitor_tools(self));
        }
        let served: ToolSet = base
            .iter()
            .map(|(_, tool)| tool.clone())
            .chain(extra)
            .collect();
        crate::tools::with_lua_tools(&served, host)
    }
}
