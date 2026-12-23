//! The spawn policy: what a session may start as a child agent, and under
//! which mode, tools and depth.
//!
//! [`authorize_spawn`] decides every spawn in one pure function before any
//! backend runs: the agent must exist and be on the caller's allowlist, the
//! tree must have depth left, the child's mode is never more permissive than
//! its parent's, and the child sees no tool its parent does not. The engine
//! runs the plan it returns.

use crate::agents::{AgentContext, AgentDefinition, AgentsRegistry, SpawnAllowList};
use rb_schema::model::ReasoningEffort;
use rb_schema::session::WorkspaceRoot;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;

// `SpawnSurface` travels in `ServerEvent::ChildSpawned`, so it lives in
// `rb_schema`.
pub use rb_schema::session::SpawnIsolation;
pub use rb_schema::session::SpawnSurface;

/// The name of the tool that starts a child agent and waits for it. A child
/// that may spawn sees it whatever its tool list says.
pub const SPAWN_TOOL_NAME: &str = "spawn";
const TRANSCRIPT_TOOL_NAME: &str = "agent_transcript";

/// The name of the tool a child spawned with an `output_schema` records its
/// result through. The engine registers it for that child alone.
pub const SUBMIT_RESULT_TOOL_NAME: &str = "submit_result";

/// The most schema a spawn may carry, in bytes serialized.
pub const MAX_OUTPUT_SCHEMA_BYTES: usize = 8 * 1024;

/// The largest result a child may record, in bytes serialized.
pub const MAX_RESULT_BYTES: usize = 64 * 1024;

/// Check the schema a spawn asks for, before any child starts: it must fit
/// [`MAX_OUTPUT_SCHEMA_BYTES`] and pass the JSON Schema subset the tools
/// check their own input schemas with. The message is the refusal the caller
/// reads.
pub fn check_output_schema(schema: &serde_json::Value) -> Result<(), String> {
    let serialized = serde_json::to_string(schema).map_err(|e| e.to_string())?;
    if serialized.len() > MAX_OUTPUT_SCHEMA_BYTES {
        return Err(format!(
            "output_schema is {} bytes serialized; the cap is {MAX_OUTPUT_SCHEMA_BYTES}",
            serialized.len()
        ));
    }
    rb_tools::schema_check::check_schema(schema)
}

/// Check a recorded child result against the schema it was recorded under,
/// and its size. The same check runs for `submit_result` in the child and for
/// what an external backend hands back.
pub fn check_result(schema: &serde_json::Value, result: &serde_json::Value) -> Result<(), String> {
    let serialized = serde_json::to_string(result).map_err(|e| e.to_string())?;
    if serialized.len() > MAX_RESULT_BYTES {
        return Err(format!(
            "result is {} bytes serialized; the cap is {MAX_RESULT_BYTES}",
            serialized.len()
        ));
    }
    rb_tools::schema_check::validate(schema, result)
}

/// A request to spawn a child agent. Shaped as a value so the agent
/// loop can build it from a tool call without holding any locks.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SpawnRequest {
    pub parent_session_id: String,
    pub agent: String,
    pub task: String,
    /// Optional short user-facing title, not part of the child's instructions.
    #[serde(default)]
    pub title: Option<String>,
    pub cwd: PathBuf,
    /// Ask for a stricter permission mode for the child than its agent's
    /// own. The child never gets a mode more permissive than its parent's or
    /// its agent's, whatever is asked.
    #[serde(default)]
    pub mode_override: Option<String>,
    /// Override the provider for the child. Resolution order is
    /// override > `agent.model.provider` > parent's current provider.
    #[serde(default)]
    pub provider_override: Option<String>,
    /// Override the model for the child. Same resolution order as
    /// `provider_override`.
    #[serde(default)]
    pub model_override: Option<String>,
    /// Requested reasoning level. Explicit off is distinct from inheritance.
    #[serde(default)]
    pub effort: Option<ReasoningEffort>,
    /// How the TUI should surface this spawn. Defaults to `Inline`
    /// (sub-agent style — no pane). Team / pipeline drivers set
    /// `Pane` so members each get their own tmux pane.
    #[serde(default)]
    pub surface: SpawnSurface,
    /// The parent's workspace roots, which the child starts with. The parent
    /// holds its session lock while the child runs, so the child cannot read
    /// them from it.
    #[serde(default)]
    pub workspace_roots: Vec<WorkspaceRoot>,
    /// The parent's tool call that asks for the spawn, when a tool call
    /// does. The child's events carry it.
    #[serde(default)]
    pub parent_tool_use_id: Option<String>,
    /// The JSON Schema the child's result must follow. Replaces the agent's
    /// own `output_schema` default wholesale; a child spawned with one gets
    /// the `submit_result` tool and answers with an object instead of prose.
    #[serde(default)]
    pub output_schema: Option<serde_json::Value>,
    /// The workspace the child runs in. `None` takes the agent definition's
    /// `isolation`, whose default is the parent's workspace.
    #[serde(default)]
    pub isolation: Option<SpawnIsolation>,
    /// The write refusal zones the parent holds: every real workspace an
    /// ancestor of the parent copied. The child inherits them, so isolation
    /// carries down the whole tree whatever its own `isolation` says.
    #[serde(default)]
    pub write_refusals: rb_tools::scope::WriteRefusals,
}

/// Resolve the (provider, model) pair the child should run under.
/// Order: spawn-call override > agent definition > parent's current.
/// Provider and model are resolved independently so a request can
/// override only the model while inheriting the provider, or vice
/// versa.
pub fn resolve_child_provider_model(
    request: &SpawnRequest,
    agent: &AgentDefinition,
    parent_provider: &str,
    parent_model: &str,
) -> (String, String) {
    let provider = request
        .provider_override
        .clone()
        .or_else(|| agent.model.provider.clone())
        .unwrap_or_else(|| parent_provider.to_string());
    let model = request
        .model_override
        .clone()
        .or_else(|| agent.model.name.clone())
        .unwrap_or_else(|| parent_model.to_string());
    (provider, model)
}

/// Lineage stamped onto a child session so observers and policy code
/// can see the call tree.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SpawnLineage {
    pub root_session_id: String,
    pub parent_session_id: String,
    /// The child's depth: one for the child of a top-level session.
    pub depth: u8,
    pub requested_agent: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SpawnResult {
    pub child_session_id: String,
    pub agent: String,
    /// The name the parent addresses the run by, besides its id.
    pub alias: String,
    pub status: rb_schema::transcript::AgentNoticeStatus,
    pub output: String,
    pub is_error: bool,
    pub elapsed_seconds: u64,
    /// What the child's requests used, when anything measured it.
    pub usage: Option<rb_schema::usage::Usage>,
    /// The object the child recorded through `submit_result`, when the spawn
    /// asked for a schema and the child handed one in.
    #[serde(default)]
    pub result: Option<serde_json::Value>,
    /// The files a `worktree` child changed in its copy, when its run could
    /// read them: `{ workspace, files, applied }`. Absent for a shared child.
    #[serde(default)]
    pub changes: Option<serde_json::Value>,
}

/// How permissive a permission mode is: the effect it gives a call no rule
/// of it matches. Modes are compared by it when a child asks for a mode
/// other than its parent's.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModeLeniency {
    Deny,
    Ask,
    Allow,
}

/// What a spawn is decided against: the session that asks and where it sits
/// in the agent tree. The host builds one per turn and puts it in the turn's
/// tool state, where the spawn tools read it.
#[derive(Clone, Debug, PartialEq)]
pub struct SpawnContext {
    pub session_id: String,
    /// The top-level session of the tree. Equal to `session_id` at top level.
    pub root_session_id: String,
    /// How many agents above this session: zero at top level.
    pub depth: u8,
    /// How many more levels may be started below this session. Zero
    /// withholds the spawn tool.
    pub remaining_depth: u8,
    /// The agent definition the session runs as. `None` at top level, which
    /// may start any registered agent.
    pub agent: Option<AgentDefinition>,
    /// The provider and model the session runs on, which a child inherits
    /// when neither its request nor its definition names one.
    pub provider: String,
    pub model: String,
    /// The session's chosen reasoning level, before model-specific bounds.
    pub effort: Option<ReasoningEffort>,
    /// The permission mode the session runs in.
    pub mode: String,
    /// Every mode the session's permission engine knows, by name.
    pub modes: BTreeMap<String, ModeLeniency>,
    /// The tools the session sees. `None`: every tool.
    pub visible_tools: Option<Vec<String>>,
    /// Whether the session is itself a fork: it inherited its parent's
    /// context. A fork may not start another fork, nor run a child in the
    /// background or wait for one.
    pub fork: bool,
}

impl SpawnContext {
    /// The context of a top-level session on `provider`/`model` in `mode`,
    /// which may start agents `max_depth` levels deep.
    pub fn top_level(
        session_id: &str,
        (provider, model): (&str, &str),
        mode: &str,
        modes: BTreeMap<String, ModeLeniency>,
        max_depth: u8,
    ) -> Self {
        Self {
            session_id: session_id.to_string(),
            root_session_id: session_id.to_string(),
            depth: 0,
            remaining_depth: max_depth,
            agent: None,
            provider: provider.to_string(),
            model: model.to_string(),
            effort: None,
            mode: mode.to_string(),
            modes,
            visible_tools: None,
            fork: false,
        }
    }

    /// Whether this session may start a child at all: it has depth left and
    /// its agent, if any, names someone it may spawn.
    pub fn can_spawn(&self) -> bool {
        self.remaining_depth > 0
            && !matches!(
                self.agent.as_ref().map(|agent| &agent.spawn.allow),
                Some(SpawnAllowList::None)
            )
    }

    /// The agents this session may start, in name order.
    pub fn spawnable(&self, registry: &AgentsRegistry) -> Vec<AgentDefinition> {
        if !self.can_spawn() {
            return Vec::new();
        }
        let mut agents = registry.list_agents();
        if let Some(agent) = &self.agent
            && let SpawnAllowList::Named { names } = &agent.spawn.allow
        {
            agents.retain(|candidate| names.contains(&candidate.name));
        }
        agents
    }
}

/// A spawn [`authorize_spawn`] let through: everything a backend needs to run
/// the child.
#[derive(Clone, Debug, PartialEq)]
pub struct ChildPlan {
    pub agent: AgentDefinition,
    pub task: String,
    pub focus: String,
    pub cwd: PathBuf,
    pub workspace_roots: Vec<WorkspaceRoot>,
    /// The provider and model the child runs on: the request's, then the
    /// agent's, then the parent's. The host may still infer the provider
    /// from a model the request named.
    pub provider: String,
    pub model: String,
    /// The level saved to the child session. When absent the model and
    /// global defaults apply. The provider request still obeys model bounds.
    pub effort: Option<ReasoningEffort>,
    /// The mode the child runs in: never more permissive than its parent's.
    pub mode: String,
    /// The tools the child sees. `None`: every tool.
    pub visible_tools: Option<Vec<String>>,
    pub lineage: SpawnLineage,
    /// How many more levels the child may start below itself.
    pub remaining_depth: u8,
    pub child_session_id: String,
    pub surface: SpawnSurface,
    /// The parent's tool call the child runs under, if a tool call started
    /// it.
    pub parent_tool_use_id: Option<String>,
    /// The JSON Schema the child's result follows, when the spawn asked for
    /// one. A child with one gets the `submit_result` tool.
    pub output_schema: Option<serde_json::Value>,
    /// The parent's context, when the child is a fork. A fork keeps the
    /// parent's prompt, tools and request shape: the engine builds its first
    /// request and its tool set from these, so the prefix the provider
    /// cached for the parent is replayed byte for byte.
    pub fork_parent: Option<SpawnContext>,
    /// The workspace the child runs in: the request's, else the agent
    /// definition's, else the parent's.
    pub isolation: SpawnIsolation,
    /// The host sets this when it creates an isolated checkout. `cwd` is its `dir`;
    /// `workspace_roots` names no root inside the real tree the copy came
    /// from.
    pub worktree: Option<ChildWorktree>,
    /// The refusal zones the child inherits from its parent, as
    /// [`SpawnRequest::write_refusals`] carries them.
    pub write_refusals: rb_tools::scope::WriteRefusals,
}

/// The isolated checkout of a shadow snapshot or a project branch. The engine builds
/// it at spawn and reads the child's changes out of it at the run's end.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ChildWorktree {
    /// The worktree, which is the child's working directory.
    pub dir: PathBuf,
    /// The parent's real tree the copy was made from.
    pub source: PathBuf,
    /// The shadow repo the copy is a worktree of, under the data
    /// directory: it outlives the workspace, so the copy's changes can be
    /// read and the copy removed without resolving the workspace again.
    #[serde(default)]
    pub shadow: PathBuf,
    /// A project checkout shares the real repository. Its shadow is empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<rb_tools::project_worktree::ProjectWorktree>,
    /// The starting commit, pinned in the shadow for a snapshot checkout.
    pub base_commit: String,
    /// Paths the copy was made without: a build directory over the file
    /// cap of the reflink copies. They ride the `changes` payload's
    /// `skipped` list, so a resumed run still names them.
    #[serde(default)]
    pub skipped: Vec<rb_tools::snapshots::SkippedPath>,
}

impl ChildPlan {
    /// Whether the child starts from its parent's context.
    pub fn is_fork(&self) -> bool {
        self.fork_parent.is_some()
    }

    /// Whether the child may start agents itself.
    pub fn can_spawn(&self) -> bool {
        self.remaining_depth > 0
    }

    /// The child's own context, for the spawns it makes. `modes` are the
    /// modes its permission engine knows.
    pub fn context(&self, modes: BTreeMap<String, ModeLeniency>) -> SpawnContext {
        SpawnContext {
            session_id: self.child_session_id.clone(),
            root_session_id: self.lineage.root_session_id.clone(),
            depth: self.lineage.depth,
            remaining_depth: self.remaining_depth,
            agent: Some(self.agent.clone()),
            provider: self.provider.clone(),
            model: self.model.clone(),
            effort: self.effort,
            mode: self.mode.clone(),
            modes,
            visible_tools: self.visible_tools.clone(),
            fork: self.is_fork(),
        }
    }
}

/// Why a spawn was refused. The text is the tool result the model reads, so
/// it says what to do instead.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SpawnRefusal {
    UnknownAgent {
        agent: String,
        known: Vec<String>,
    },
    /// The caller's agent may not start this one.
    NotAllowed {
        parent_agent: String,
        agent: String,
        allowed: Vec<String>,
    },
    /// The tree has no depth left below the caller.
    DepthLimit {
        depth: u8,
    },
    /// The mode asked for is not one the session knows.
    UnknownMode {
        mode: String,
    },
    /// The `output_schema` the spawn asked for does not pass the checker, or
    /// is too large. The child never starts.
    BadOutputSchema {
        reason: String,
    },
    /// The spawn asked to override the provider or model of a fork, which
    /// runs on its parent's: a different model would not continue the same
    /// context.
    ForkOverride {
        field: String,
    },
    /// A fork child asked to start a fork. A session that already inherited
    /// its parent's context may not branch it again.
    ForkOfFork {
        agent: String,
    },
}

impl fmt::Display for SpawnRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownAgent { agent, known } => write!(
                f,
                "unknown agent: {agent}. Known agents: {}. Pick one of them.",
                list(known)
            ),
            Self::NotAllowed {
                parent_agent,
                agent,
                allowed,
            } if allowed.is_empty() => write!(
                f,
                "the {parent_agent} agent may not start other agents, so {agent} was not \
                 started. Do the work yourself. Do not retry."
            ),
            Self::NotAllowed {
                parent_agent,
                agent,
                allowed,
            } => write!(
                f,
                "the {parent_agent} agent may not start {agent}. It may start: {}.",
                list(allowed)
            ),
            Self::DepthLimit { depth } => write!(
                f,
                "spawn depth limit reached: this agent runs {depth} level(s) below the \
                 user's session and may not start another. Do the work yourself. Do not \
                 retry."
            ),
            Self::UnknownMode { mode } => write!(
                f,
                "unknown permission mode: {mode}. Leave the mode out to use the agent's own."
            ),
            Self::BadOutputSchema { reason } => {
                write!(f, "output_schema refused: {reason}")
            }
            Self::ForkOverride { field } => write!(
                f,
                "a fork runs on its parent's provider and model with the same effort. This spawn named \
                 {field}. Leave it out and spawn the fork again."
            ),
            Self::ForkOfFork { agent } => write!(
                f,
                "the {agent} agent continues this session's own context, and a session \
                 that already did may not start another. Do the work yourself. Do not \
                 retry."
            ),
        }
    }
}

impl std::error::Error for SpawnRefusal {}

fn list(names: &[String]) -> String {
    if names.is_empty() {
        "none".to_string()
    } else {
        names.join(", ")
    }
}

/// Decide a spawn: whether `parent` may start `request` from `registry`, and
/// what the child runs with.
///
/// - The agent must exist (D3 in the agents map) and be on the parent agent's
///   allowlist. A top-level session may start any agent.
/// - The parent must have depth left (D4). The child keeps the smaller of
///   what the parent has left below it and what its own definition allows.
/// - The child runs in its parent's mode, or in the agent's own or the
///   requested mode when that is strictly less permissive (D1). A request
///   can tighten the agent's mode, never loosen it.
/// - The child sees the intersection of its own tools and the parent's
///   (D5), plus the spawn tool when it may start agents itself, plus
///   `submit_result` when the spawn asks for a schema-validated result.
pub fn authorize_spawn(
    parent: &SpawnContext,
    request: &SpawnRequest,
    registry: &AgentsRegistry,
) -> Result<ChildPlan, SpawnRefusal> {
    let agent =
        registry
            .get_agent(&request.agent)
            .cloned()
            .ok_or_else(|| SpawnRefusal::UnknownAgent {
                agent: request.agent.clone(),
                known: registry.agent_names(),
            })?;
    if let Some(parent_agent) = &parent.agent {
        let allowed = match &parent_agent.spawn.allow {
            SpawnAllowList::All => true,
            SpawnAllowList::Named { names } => names.contains(&agent.name),
            SpawnAllowList::None => false,
        };
        if !allowed {
            return Err(SpawnRefusal::NotAllowed {
                parent_agent: parent_agent.name.clone(),
                agent: agent.name.clone(),
                allowed: parent
                    .spawnable(registry)
                    .into_iter()
                    .map(|a| a.name)
                    .collect(),
            });
        }
    }
    if parent.remaining_depth == 0 {
        return Err(SpawnRefusal::DepthLimit {
            depth: parent.depth,
        });
    }
    let remaining_depth = match agent.spawn.allow {
        SpawnAllowList::None => 0,
        _ => effective_max_depth(parent.remaining_depth - 1, agent.spawn.max_depth, u8::MAX),
    };
    let mode = child_mode(parent, request, &agent)?;
    // A fork keeps its parent's provider and model: a different one would
    // not continue the same context. The definition cannot name others (a
    // load error refuses it), so only the request's overrides can try.
    let fork = agent.context == AgentContext::Fork;
    if fork && parent.fork {
        return Err(SpawnRefusal::ForkOfFork {
            agent: agent.name.clone(),
        });
    }
    if fork && let Some(provider) = &request.provider_override {
        return Err(SpawnRefusal::ForkOverride {
            field: format!("the provider {provider}"),
        });
    }
    if fork && let Some(model) = &request.model_override {
        return Err(SpawnRefusal::ForkOverride {
            field: format!("the model {model}"),
        });
    }
    if fork && let Some(effort) = request.effort {
        return Err(SpawnRefusal::ForkOverride {
            field: format!("the reasoning effort {effort}"),
        });
    }
    let effort = if fork {
        parent.effort
    } else {
        request
            .effort
            .or(agent.model.reasoning_effort)
            .or(parent.effort)
    };
    let (provider, model) = if fork {
        (parent.provider.clone(), parent.model.clone())
    } else {
        resolve_child_provider_model(request, &agent, &parent.provider, &parent.model)
    };
    // The request's schema replaces the agent's default wholesale. A bad one
    // refuses the spawn before any child starts.
    let output_schema = request
        .output_schema
        .clone()
        .or_else(|| agent.output_schema.clone());
    if let Some(schema) = &output_schema {
        check_output_schema(schema).map_err(|reason| SpawnRefusal::BadOutputSchema { reason })?;
    }

    let can_spawn = remaining_depth > 0;
    let wants_result = output_schema.is_some();
    let visible_tools = if fork {
        // A fork sees exactly the tools its parent's requests list, so its
        // own first request keeps the parent's cached prefix. `None` at the
        // parent means every tool, and `submit_result` shows with the rest.
        parent.visible_tools.clone().map(|mut names| {
            if wants_result {
                names.push(SUBMIT_RESULT_TOOL_NAME.to_string());
            }
            names
        })
    } else {
        intersect_tool_visibility(parent.visible_tools.as_deref(), &agent).map(|mut names| {
            names.retain(|name| {
                name != SPAWN_TOOL_NAME
                    && name != TRANSCRIPT_TOOL_NAME
                    && name != SUBMIT_RESULT_TOOL_NAME
            });
            if can_spawn {
                names.push(SPAWN_TOOL_NAME.to_string());
                names.push(TRANSCRIPT_TOOL_NAME.to_string());
            }
            // The tool the child hands its result in with is not one its
            // agent's tool list could have named.
            if wants_result {
                names.push(SUBMIT_RESULT_TOOL_NAME.to_string());
            }
            names
        })
    };

    Ok(ChildPlan {
        task: request.task.clone(),
        focus: rb_schema::agent_focus(request.title.as_deref(), &request.task),
        cwd: request.cwd.clone(),
        workspace_roots: request.workspace_roots.clone(),
        provider,
        model,
        effort,
        mode,
        visible_tools,
        lineage: SpawnLineage {
            root_session_id: parent.root_session_id.clone(),
            parent_session_id: parent.session_id.clone(),
            depth: parent.depth.saturating_add(1),
            requested_agent: agent.name.clone(),
        },
        remaining_depth,
        child_session_id: uuid::Uuid::new_v4().to_string(),
        surface: request.surface,
        parent_tool_use_id: request.parent_tool_use_id.clone(),
        output_schema,
        fork_parent: fork.then(|| parent.clone()),
        isolation: request.isolation.unwrap_or(agent.isolation),
        worktree: None,
        write_refusals: request.write_refusals.clone(),
        agent,
    })
}

/// The child's mode: the parent's, unless the agent's own mode or the one
/// the request asks for is strictly less permissive, in which case the
/// strictest of them. A mode as permissive as the parent's under another
/// name may still differ rule by rule, so only the parent's own mode is
/// known to be no wider than the parent's. A request can tighten the
/// agent's mode, never loosen it.
fn child_mode(
    parent: &SpawnContext,
    request: &SpawnRequest,
    agent: &AgentDefinition,
) -> Result<String, SpawnRefusal> {
    let leniency_of = |mode: &str| parent.modes.get(mode).copied();
    let mut mode = parent.mode.clone();
    // A parent mode the engine does not list is treated as the strictest.
    let mut leniency = leniency_of(&mode).unwrap_or(ModeLeniency::Deny);
    for wanted in [&agent.permission.mode, &request.mode_override]
        .into_iter()
        .flatten()
    {
        if *wanted == mode {
            continue;
        }
        let Some(wanted_leniency) = leniency_of(wanted) else {
            return Err(SpawnRefusal::UnknownMode {
                mode: wanted.clone(),
            });
        };
        if wanted_leniency < leniency {
            mode = wanted.clone();
            leniency = wanted_leniency;
        }
    }
    Ok(mode)
}

/// Compute the visible-tools set for a child agent by intersecting
/// the parent's set with the child agent's `tools` capability.
///
/// Returns `Option<Vec<String>>` that can be handed verbatim to
/// `RunTurnOptions::visible_tools`:
/// - `None` — no narrowing; the child should see the full tool
///   registry. This happens when the child declares `All` and the
///   parent has no narrowing context (top-level session).
/// - `Some(set)` — the child is restricted to `set`. May be empty
///   (child declares `None`), which the agent loop interprets as
///   "hide every tool" — deliberately distinct from `None` ("all").
///
/// `parent_visible` is `None` when the parent has no narrowing applied
/// (e.g. the top-level user session).
pub fn intersect_tool_visibility(
    parent_visible: Option<&[String]>,
    child: &AgentDefinition,
) -> Option<Vec<String>> {
    use crate::agents::ToolCapability;

    let child_set: Vec<String> = match &child.tools {
        ToolCapability::All => {
            // Child says "all" — defer to whatever the parent allows.
            // If the parent has no narrowing context (`parent_visible
            // == None`, e.g. a top-level session), the child inherits
            // no restriction, so return `None`: the agent loop applies
            // the full tool registry. Returning `Some(vec![])` here
            // would instead hide every tool (the loop filters
            // descriptors against the allowed list), so `None` is the
            // only correct "all" value.
            return parent_visible.map(|s| s.to_vec());
        }
        ToolCapability::None => Vec::new(),
        ToolCapability::Named { names } => names.clone(),
    };

    Some(match parent_visible {
        None => child_set,
        Some(parent) => child_set
            .into_iter()
            .filter(|name| parent.iter().any(|p| p == name))
            .collect(),
    })
}

/// Cap a child's spawn depth at the minimum of (parent remaining,
/// child declaration, hard cap). Rust enforces the cap because it
/// protects the runtime; Lua chooses defaults.
pub fn effective_max_depth(parent_remaining: u8, child_declaration: u8, hard_cap: u8) -> u8 {
    parent_remaining.min(child_declaration).min(hard_cap)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::{
        AgentContext, AgentModelDefaults, AgentPermissionDefaults, AgentPrompt, SpawnAllowList,
        SpawnCapability, ToolCapability,
    };

    fn agent_with(tools: ToolCapability, mode: Option<&str>) -> AgentDefinition {
        AgentDefinition {
            name: "child".to_string(),
            label: "Child".to_string(),
            description: String::new(),
            prompt: AgentPrompt::Text {
                text: String::new(),
            },
            model: AgentModelDefaults::default(),
            tools,
            permission: AgentPermissionDefaults {
                mode: mode.map(String::from),
                ..AgentPermissionDefaults::default()
            },
            spawn: SpawnCapability {
                allow: SpawnAllowList::None,
                max_depth: 0,
            },
            context: AgentContext::default(),
            output_schema: None,
            limits: Default::default(),
            isolation: Default::default(),
        }
    }

    #[test]
    fn intersection_named_against_named_parent() {
        let agent = agent_with(
            ToolCapability::Named {
                names: vec!["read_file".into(), "write_file".into(), "shell".into()],
            },
            None,
        );
        let parent = vec!["read_file".to_string(), "shell".to_string()];
        let visible = intersect_tool_visibility(Some(&parent), &agent);
        assert_eq!(
            visible,
            Some(vec!["read_file".to_string(), "shell".to_string()])
        );
    }

    #[test]
    fn intersection_none_yields_empty_some() {
        // `ToolCapability::None` (child declares no tools) is a real,
        // intentional restriction — distinct from `None` (no narrowing).
        // The agent loop hides every tool for `Some(vec![])`.
        let agent = agent_with(ToolCapability::None, None);
        assert_eq!(intersect_tool_visibility(None, &agent), Some(Vec::new()));
        assert_eq!(
            intersect_tool_visibility(Some(&["read_file".into()]), &agent),
            Some(Vec::new())
        );
    }

    #[test]
    fn intersection_all_inherits_parent_narrowing() {
        let agent = agent_with(ToolCapability::All, None);

        // With a parent restriction, "all" means "all that the parent
        // permits" — useful for delegating with a narrower frame.
        let parent = vec!["read_file".to_string()];
        let visible = intersect_tool_visibility(Some(&parent), &agent);
        assert_eq!(visible, Some(vec!["read_file".to_string()]));
    }

    #[test]
    fn all_with_no_parent_narrowing_is_none_not_empty_some() {
        // Regression: previously the function returned an empty Vec for
        // `All` + no parent narrowing. That forced every caller to
        // convert empty -> None before `RunTurnOptions::visible_tools`,
        // because `Some(vec![])` hides ALL tools in the agent loop
        // (turn/request.rs filters descriptors against the allowed list). The
        // function now returns `None` directly for this case so callers
        // can use the result verbatim and a forgetful caller can no
        // longer accidentally blindfold an "all" child.
        let agent = agent_with(ToolCapability::All, None);
        assert_eq!(intersect_tool_visibility(None, &agent), None);
    }

    fn agent_with_model(provider: Option<&str>, model: Option<&str>) -> AgentDefinition {
        AgentDefinition {
            name: "child".into(),
            label: "Child".into(),
            description: String::new(),
            prompt: AgentPrompt::Text {
                text: String::new(),
            },
            model: AgentModelDefaults {
                provider: provider.map(String::from),
                name: model.map(String::from),
                temperature: None,
                max_tokens: None,
                reasoning_effort: None,
            },
            tools: ToolCapability::None,
            permission: AgentPermissionDefaults::default(),
            spawn: SpawnCapability {
                allow: SpawnAllowList::None,
                max_depth: 0,
            },
            context: AgentContext::default(),
            output_schema: None,
            limits: Default::default(),
            isolation: Default::default(),
        }
    }

    fn req_with(provider: Option<&str>, model: Option<&str>) -> SpawnRequest {
        SpawnRequest {
            write_refusals: Default::default(),
            parent_session_id: "p".into(),
            agent: "child".into(),
            task: "t".into(),
            cwd: "/".into(),
            mode_override: None,
            title: None,
            provider_override: provider.map(String::from),
            model_override: model.map(String::from),
            effort: None,
            surface: crate::agents::SpawnSurface::Inline,
            workspace_roots: Vec::new(),
            parent_tool_use_id: None,
            output_schema: None,
            isolation: None,
        }
    }

    #[test]
    fn the_call_beats_the_agent_which_beats_the_parent_and_each_is_resolved_on_its_own() {
        // (what, the agent's provider and model, the call's provider and
        // model, the parent's provider and model, the child's)
        let cases = [
            (
                "nothing set: the parent's",
                (None, None),
                (None, None),
                ("anthropic", "sonnet"),
                ("anthropic", "sonnet"),
            ),
            (
                "the agent's beats the parent's",
                (Some("openai-chatgpt"), Some("haiku")),
                (None, None),
                ("anthropic", "sonnet"),
                ("openai-chatgpt", "haiku"),
            ),
            (
                "the call's beats the agent's",
                (Some("anthropic"), Some("opus")),
                (Some("openai-chatgpt"), Some("haiku")),
                ("anthropic", "sonnet"),
                ("openai-chatgpt", "haiku"),
            ),
            (
                "a model override leaves the agent's provider alone",
                (Some("anthropic"), None),
                (None, Some("opus")),
                ("openai-chatgpt", "haiku"),
                ("anthropic", "opus"),
            ),
        ];
        for (
            what,
            (agent_provider, agent_model),
            (provider, model),
            (parent_provider, parent_model),
            (want_provider, want_model),
        ) in cases
        {
            let agent = agent_with_model(agent_provider, agent_model);
            let req = req_with(provider, model);
            let (p, m) = resolve_child_provider_model(&req, &agent, parent_provider, parent_model);
            assert_eq!(
                (p.as_str(), m.as_str()),
                (want_provider, want_model),
                "{what}"
            );
        }
    }

    #[test]
    fn depth_takes_minimum_of_three_inputs() {
        assert_eq!(effective_max_depth(2, 5, 3), 2);
        assert_eq!(effective_max_depth(5, 1, 3), 1);
        assert_eq!(effective_max_depth(5, 5, 0), 0);
    }

    fn spawner(name: &str, allow: SpawnAllowList, max_depth: u8, mode: &str) -> AgentDefinition {
        AgentDefinition {
            name: name.to_string(),
            spawn: SpawnCapability { allow, max_depth },
            ..agent_with(
                ToolCapability::Named {
                    names: vec!["read_file".into(), "shell".into()],
                },
                Some(mode),
            )
        }
    }

    fn registry_of(agents: &[AgentDefinition]) -> AgentsRegistry {
        let mut registry = AgentsRegistry::default();
        for agent in agents {
            registry.register_agent(agent.clone()).expect("register");
        }
        registry
    }

    fn modes() -> BTreeMap<String, ModeLeniency> {
        [
            ("plan", ModeLeniency::Deny),
            ("readonly", ModeLeniency::Deny),
            ("regular", ModeLeniency::Ask),
            ("dangerous", ModeLeniency::Allow),
        ]
        .into_iter()
        .map(|(name, leniency)| (name.to_string(), leniency))
        .collect()
    }

    fn ask(agent: &str, mode: Option<&str>) -> SpawnRequest {
        SpawnRequest {
            mode_override: mode.map(String::from),
            agent: agent.into(),
            ..req_with(None, None)
        }
    }

    #[test]
    fn spawn_effort_prefers_the_call_then_definition_then_parent_and_preserves_off() {
        use ReasoningEffort::{High, Low, Off};
        let plain = spawner("plain", SpawnAllowList::None, 0, "regular");
        let mut custom = spawner("custom", SpawnAllowList::None, 0, "regular");
        custom.model.reasoning_effort = Some(Low);
        let registry = registry_of(&[plain, custom]);
        let mut parent = SpawnContext::top_level("p", ("prov", "mod"), "plan", modes(), 2);

        let plain = ask("plain", None);
        assert_eq!(
            authorize_spawn(&parent, &plain, &registry).unwrap().effort,
            None
        );
        parent.effort = Some(High);
        assert_eq!(
            authorize_spawn(&parent, &plain, &registry).unwrap().effort,
            Some(High)
        );
        let mut request = ask("custom", None);
        assert_eq!(
            authorize_spawn(&parent, &request, &registry)
                .unwrap()
                .effort,
            Some(Low)
        );
        request.effort = Some(Off);
        let plan = authorize_spawn(&parent, &request, &registry).unwrap();
        assert_eq!(plan.effort, Some(Off));
        assert_eq!(plan.context(modes()).effort, Some(Off));
    }

    /// A call's `isolation` wins over the agent's, which wins over the
    /// parent's workspace. The plan names no worktree until the host makes
    /// one.
    #[test]
    fn the_calls_isolation_wins_and_worktree_comes_from_the_host() {
        let shared = spawner("shared", SpawnAllowList::None, 0, "regular");
        let isolated = AgentDefinition {
            isolation: SpawnIsolation::Worktree,
            ..spawner("isolated", SpawnAllowList::None, 0, "regular")
        };
        let registry = registry_of(&[shared, isolated]);
        let parent = SpawnContext::top_level("p", ("prov", "mod"), "plan", modes(), 2);

        let plain = authorize_spawn(&parent, &ask("shared", None), &registry).expect("plan");
        assert_eq!(plain.isolation, SpawnIsolation::Shared);
        assert!(plain.worktree.is_none());

        let agent_default =
            authorize_spawn(&parent, &ask("isolated", None), &registry).expect("plan");
        assert_eq!(agent_default.isolation, SpawnIsolation::Worktree);
        assert!(agent_default.worktree.is_none());

        let mut asked = ask("shared", None);
        asked.isolation = Some(SpawnIsolation::Worktree);
        let overridden = authorize_spawn(&parent, &asked, &registry).expect("plan");
        assert_eq!(overridden.isolation, SpawnIsolation::Worktree);
    }

    /// D1: a model in plan mode asked for an `allow` child and got one.
    #[test]
    fn a_child_never_runs_in_a_mode_more_permissive_than_its_parent() {
        let executor = spawner("executor", SpawnAllowList::None, 0, "regular");
        let registry = registry_of(&[executor]);
        let parent = SpawnContext::top_level("p", ("prov", "mod"), "plan", modes(), 2);

        let asked_allow = authorize_spawn(&parent, &ask("executor", Some("dangerous")), &registry);
        assert_eq!(asked_allow.expect("plan").mode, "plan");
        let own_mode = authorize_spawn(&parent, &ask("executor", None), &registry);
        assert_eq!(own_mode.expect("plan").mode, "plan");

        // A stricter mode than the parent's is kept.
        let regular = SpawnContext::top_level("p", ("prov", "mod"), "regular", modes(), 2);
        let stricter = authorize_spawn(&regular, &ask("executor", Some("plan")), &registry);
        assert_eq!(stricter.expect("plan").mode, "plan");
        // Another mode just as permissive is not: its rules may differ.
        let plan = SpawnContext::top_level("p", ("prov", "mod"), "plan", modes(), 2);
        let sideways = authorize_spawn(&plan, &ask("executor", Some("readonly")), &registry);
        assert_eq!(sideways.expect("plan").mode, "plan");
        // A request tightens the agent's own mode, never loosens it.
        let explore = spawner("explore", SpawnAllowList::None, 0, "plan");
        let registry_plan = registry_of(&[explore]);
        let allow = SpawnContext::top_level("p", ("prov", "mod"), "dangerous", modes(), 2);
        let loosened = authorize_spawn(&allow, &ask("explore", Some("regular")), &registry_plan);
        assert_eq!(loosened.expect("plan").mode, "plan");
        let executor_under_allow = authorize_spawn(&allow, &ask("executor", None), &registry);
        assert_eq!(executor_under_allow.expect("regular").mode, "regular");
        // A mode nobody defined is refused rather than guessed at.
        let unknown = authorize_spawn(&regular, &ask("executor", Some("yolo")), &registry);
        assert_eq!(
            unknown.expect_err("refused"),
            SpawnRefusal::UnknownMode {
                mode: "yolo".into()
            }
        );
    }

    /// D3: the planner (`allow = {"explore"}`) could start the executor.
    #[test]
    fn an_agent_starts_only_the_agents_its_allowlist_names() {
        let explore = spawner("explore", SpawnAllowList::None, 0, "plan");
        let executor = spawner("executor", SpawnAllowList::None, 0, "regular");
        let planner = spawner(
            "planner",
            SpawnAllowList::Named {
                names: vec!["explore".into()],
            },
            1,
            "plan",
        );
        let registry = registry_of(&[explore, executor.clone(), planner.clone()]);
        let mut parent = SpawnContext::top_level("p", ("prov", "mod"), "plan", modes(), 3);
        parent.agent = Some(planner);
        parent.depth = 1;

        assert!(authorize_spawn(&parent, &ask("explore", None), &registry).is_ok());
        let refused = authorize_spawn(&parent, &ask("executor", None), &registry)
            .expect_err("not on the allowlist");
        assert_eq!(
            refused,
            SpawnRefusal::NotAllowed {
                parent_agent: "planner".into(),
                agent: "executor".into(),
                allowed: vec!["explore".into()],
            }
        );

        parent.agent = Some(executor);
        let none = authorize_spawn(&parent, &ask("explore", None), &registry)
            .expect_err("an agent with no allowlist starts nobody");
        assert!(
            none.to_string().contains("may not start other agents"),
            "{none}"
        );

        let unknown = authorize_spawn(
            &SpawnContext::top_level("p", ("prov", "mod"), "plan", modes(), 3),
            &ask("ghost", None),
            &registry,
        )
        .expect_err("unknown");
        assert!(
            unknown.to_string().contains("unknown agent: ghost"),
            "{unknown}"
        );
    }

    /// D4: an agent with `allow = "*"` recursed until the semaphore stopped it.
    #[test]
    fn the_tree_stops_at_its_depth_limit() {
        let looper = spawner("looper", SpawnAllowList::All, 10, "plan");
        let registry = registry_of(std::slice::from_ref(&looper));
        let mut context = SpawnContext::top_level("root", ("prov", "mod"), "plan", modes(), 3);
        let mut depths = Vec::new();
        loop {
            match authorize_spawn(&context, &ask("looper", None), &registry) {
                Ok(plan) => {
                    depths.push((plan.lineage.depth, plan.remaining_depth));
                    assert_eq!(plan.lineage.root_session_id, "root");
                    context = plan.context(modes());
                }
                Err(refusal) => {
                    assert_eq!(refusal, SpawnRefusal::DepthLimit { depth: 3 });
                    break;
                }
            }
        }
        assert_eq!(depths, vec![(1, 2), (2, 1), (3, 0)]);
        assert!(
            !context.can_spawn(),
            "the last child is not offered the tool"
        );

        // A definition's own limit applies below the session's.
        let shallow = spawner("shallow", SpawnAllowList::All, 1, "plan");
        let registry = registry_of(&[shallow]);
        let plan = authorize_spawn(
            &SpawnContext::top_level("root", ("prov", "mod"), "plan", modes(), 3),
            &ask("shallow", None),
            &registry,
        )
        .expect("spawn");
        assert_eq!(plan.remaining_depth, 1);
    }

    /// D5: a narrowed parent started a child with more tools than it had.
    #[test]
    fn a_child_sees_no_tool_its_parent_does_not() {
        let narrow = spawner(
            "narrow",
            SpawnAllowList::Named {
                names: vec!["wide".into()],
            },
            1,
            "plan",
        );
        let wide = AgentDefinition {
            tools: ToolCapability::Named {
                names: vec!["read_file".into(), "write_file".into(), "shell".into()],
            },
            ..spawner("wide", SpawnAllowList::None, 0, "plan")
        };
        let all = AgentDefinition {
            tools: ToolCapability::All,
            ..spawner("all", SpawnAllowList::None, 0, "plan")
        };
        let registry = registry_of(&[narrow.clone(), wide, all]);
        let top = SpawnContext::top_level("root", ("prov", "mod"), "plan", modes(), 3);
        let narrow_plan = authorize_spawn(&top, &ask("narrow", None), &registry).expect("spawn");
        // The child may spawn, so it sees the spawn tool beside its own.
        assert_eq!(
            narrow_plan.visible_tools,
            Some(vec![
                "read_file".into(),
                "shell".into(),
                SPAWN_TOOL_NAME.into(),
                TRANSCRIPT_TOOL_NAME.into()
            ])
        );
        let narrow_context = narrow_plan.context(modes());
        let wide_plan =
            authorize_spawn(&narrow_context, &ask("wide", None), &registry).expect("spawn");
        assert_eq!(
            wide_plan.visible_tools,
            Some(vec!["read_file".into(), "shell".into()]),
            "write_file is not the parent's to hand down, nor is spawn"
        );

        // "All" under a top-level parent is every tool.
        let all_plan = authorize_spawn(&top, &ask("all", None), &registry).expect("spawn");
        assert_eq!(all_plan.visible_tools, None);
    }
}
