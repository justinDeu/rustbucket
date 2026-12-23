use anyhow::{Result, anyhow};
use mlua::{Lua, Table, Value};
use rb_agent::agents::{
    AgentContext, AgentDefinition, AgentLimits, AgentModelDefaults, AgentPermissionDefaults,
    AgentPrompt, AgentsRegistry, ApprovalRouting, FailurePolicy, PermissionCombineMode,
    PipelineDefinition, PipelineInput, PipelineInputKind, PipelineNode, PipelinePolicy,
    PipelineTaskTemplate, SpawnAllowList, SpawnCapability, TeamPolicy, TeamTemplateDefinition,
    TeamTemplateMember, ToolCapability,
};
use rb_schema::model::ReasoningEffort;
use rb_schema::session::SpawnIsolation;
use std::sync::{Arc, Mutex};

/// Public entry point used by the LuaHost during construction.
pub fn register_agents_api(lua: &Lua, registry: Arc<Mutex<AgentsRegistry>>) -> Result<()> {
    register_inner(lua, registry).map_err(|e| anyhow!("register_agents_api: {e}"))
}

fn register_inner(lua: &Lua, registry: Arc<Mutex<AgentsRegistry>>) -> mlua::Result<()> {
    let rb = rb_lua::rb_table(lua)?;
    register_team_template_namespace(lua, &rb, registry.clone())?;
    register_pipeline_namespace(lua, &rb, registry.clone())?;
    Ok(())
}

// ---------------------------------------------------------------------------
// rb.team_template
// ---------------------------------------------------------------------------

fn register_team_template_namespace(
    lua: &Lua,
    rb: &Table,
    registry: Arc<Mutex<AgentsRegistry>>,
) -> mlua::Result<()> {
    let tt = lua.create_table()?;

    {
        let reg = registry.clone();
        let f = lua.create_function(move |_, (name, tbl): (String, Table)| {
            let def = parse_team_template(&name, &tbl).map_err(rt_err)?;
            reg.lock()
                .map_err(lock_err)?
                .register_team_template(def)
                .map_err(rt_err)?;
            Ok(())
        })?;
        tt.set("register", f)?;
    }

    {
        let reg = registry.clone();
        let f = lua.create_function(move |lua, name: String| {
            let locked = reg.lock().map_err(lock_err)?;
            let tmpl = locked
                .get_team_template(&name)
                .ok_or_else(|| {
                    mlua::Error::RuntimeError(format!("team template {name} not registered"))
                })?
                .clone();
            drop(locked);
            team_template_to_table(lua, &tmpl)
        })?;
        tt.set("get", f)?;
    }

    {
        let reg = registry.clone();
        let f = lua.create_function(move |_, ()| {
            let names = reg.lock().map_err(lock_err)?.team_template_names();
            Ok(names)
        })?;
        tt.set("names", f)?;
    }

    {
        let reg = registry.clone();
        let f = lua.create_function(move |_, ()| {
            reg.lock().map_err(lock_err)?.clear_team_templates();
            Ok(())
        })?;
        tt.set("clear_all", f)?;
    }

    rb.set("team_template", tt)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// rb.pipeline
// ---------------------------------------------------------------------------

fn register_pipeline_namespace(
    lua: &Lua,
    rb: &Table,
    registry: Arc<Mutex<AgentsRegistry>>,
) -> mlua::Result<()> {
    let pl = lua.create_table()?;

    {
        let reg = registry.clone();
        let f = lua.create_function(move |_, (name, tbl): (String, Table)| {
            let def = parse_pipeline(&name, &tbl).map_err(rt_err)?;
            reg.lock()
                .map_err(lock_err)?
                .register_pipeline(def)
                .map_err(rt_err)?;
            Ok(())
        })?;
        pl.set("register", f)?;
    }

    {
        let reg = registry.clone();
        let f = lua.create_function(move |lua, name: String| {
            let locked = reg.lock().map_err(lock_err)?;
            let pipeline = locked
                .get_pipeline(&name)
                .ok_or_else(|| {
                    mlua::Error::RuntimeError(format!("pipeline {name} not registered"))
                })?
                .clone();
            drop(locked);
            pipeline_to_table(lua, &pipeline)
        })?;
        pl.set("get", f)?;
    }

    {
        let reg = registry.clone();
        let f = lua.create_function(move |_, ()| {
            let names = reg.lock().map_err(lock_err)?.pipeline_names();
            Ok(names)
        })?;
        pl.set("names", f)?;
    }

    {
        let reg = registry.clone();
        let f = lua.create_function(move |_, ()| {
            reg.lock().map_err(lock_err)?.clear_pipelines();
            Ok(())
        })?;
        pl.set("clear_all", f)?;
    }

    rb.set("pipeline", pl)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Lua → Rust conversion
// ---------------------------------------------------------------------------

pub(super) fn parse_agent(lua: &Lua, name: &str, tbl: &Table) -> Result<AgentDefinition> {
    let label = opt_string(tbl, "label")?.unwrap_or_else(|| name.to_string());
    let description = opt_string(tbl, "description")?.unwrap_or_default();
    let prompt = parse_agent_prompt(lua, name, tbl)?;
    let model = parse_model_defaults(tbl)?;
    let tools = parse_tool_capability(tbl)?;
    let permission = parse_agent_permission(tbl)?;
    let spawn = parse_spawn_capability(tbl)?;
    let context = parse_agent_context(tbl)?;
    let output_schema = parse_output_schema(tbl)?;
    let limits = parse_agent_limits(tbl)?;
    let isolation = parse_isolation(tbl)?;
    if context == AgentContext::Fork {
        // A fork keeps its parent's prompt, tools and model, so naming any
        // of them would only be contradicted at spawn time.
        for forbidden in ["prompt", "tools", "model"] {
            if tbl.contains_key(forbidden).map_err(map_lua)? {
                return Err(anyhow!(
                    "a fork agent may not set {forbidden}: it keeps its parent's. \
                     Remove the field, or register it with context = \"task\"."
                ));
            }
        }
    }

    Ok(AgentDefinition {
        name: name.to_string(),
        label,
        description,
        prompt,
        model,
        tools,
        permission,
        spawn,
        context,
        output_schema,
        limits,
        isolation,
    })
}

/// The workspace the agent's spawns run in unless a call names its own:
/// shared, a private snapshot, or a linked project branch.
fn parse_isolation(tbl: &Table) -> Result<SpawnIsolation> {
    match tbl.get::<Value>("isolation").map_err(map_lua)? {
        Value::Nil => Ok(SpawnIsolation::default()),
        Value::String(s) => match s.to_str().map_err(map_lua)?.to_string() {
            ref word if word == "shared" => Ok(SpawnIsolation::Shared),
            ref word if word == "worktree" => Ok(SpawnIsolation::Worktree),
            ref word if word == "project_worktree" => Ok(SpawnIsolation::ProjectWorktree),
            other => Err(anyhow!(
                "agent.isolation must be \"shared\", \"worktree\" or \"project_worktree\", got {other:?}"
            )),
        },
        other => Err(anyhow!(
            "agent.isolation must be \"shared\", \"worktree\" or \"project_worktree\", got {:?}",
            other.type_name()
        )),
    }
}

/// The agent's default `output_schema`, checked where it is declared so a
/// bad one fails the registration and not the first spawn that relies on it.
/// A spawn's own schema replaces it wholesale.
fn parse_output_schema(tbl: &Table) -> Result<Option<serde_json::Value>> {
    let schema = tbl.get::<Value>("output_schema").map_err(map_lua)?;
    match schema {
        Value::Nil => Ok(None),
        Value::Table(_) => {
            let mut schema = rb_lua::json::from_lua(&schema)
                .map_err(|e| anyhow!("agent.output_schema is not JSON data: {e}"))?;
            // Lua has one empty table where JSON has `{}` and `[]`: the
            // schema's own empty tables become the arrays the subset checker
            // reads.
            rb_tools::schema_check::normalize(&mut schema);
            rb_agent::agents::check_output_schema(&schema)
                .map_err(|reason| anyhow!("agent.output_schema refused: {reason}"))?;
            Ok(Some(schema))
        }
        other => Err(anyhow!(
            "agent.output_schema must be a table, got {:?}",
            other.type_name()
        )),
    }
}

fn parse_agent_prompt(lua: &Lua, name: &str, tbl: &Table) -> Result<AgentPrompt> {
    match tbl.get::<Value>("prompt").map_err(map_lua)? {
        Value::String(s) => Ok(AgentPrompt::Text {
            text: s.to_str().map_err(map_lua)?.to_string(),
        }),
        // The prompt registry keeps the function, and assembly runs it as
        // the agent's `core.agent` text (plugins 16.2).
        Value::Function(function) => {
            let prompts = super::api::prompt::PromptApi::of(lua)
                .ok_or_else(|| anyhow!("agent.prompt: this VM runs no prompt functions"))?;
            let key = prompts.agent_prompt(lua, name, function).map_err(map_lua)?;
            Ok(AgentPrompt::LuaFunction { name: key })
        }
        Value::Nil => Ok(AgentPrompt::Text {
            text: String::new(),
        }),
        other => Err(anyhow!(
            "agent.prompt must be a string or function, got {:?}",
            other.type_name()
        )),
    }
}

fn parse_model_defaults(tbl: &Table) -> Result<AgentModelDefaults> {
    match tbl.get::<Value>("model").map_err(map_lua)? {
        Value::Nil => Ok(AgentModelDefaults::default()),
        Value::Table(m) => Ok(AgentModelDefaults {
            provider: opt_string(&m, "provider")?,
            name: opt_string(&m, "name")?,
            temperature: opt_f32(&m, "temperature")?,
            max_tokens: opt_u32(&m, "max_tokens")?,
            reasoning_effort: opt_reasoning_effort(&m)?,
        }),
        other => Err(anyhow!(
            "agent.model must be a table, got {:?}",
            other.type_name()
        )),
    }
}

fn parse_tool_capability(tbl: &Table) -> Result<ToolCapability> {
    match tbl.get::<Value>("tools").map_err(map_lua)? {
        Value::Nil => Ok(ToolCapability::None),
        Value::String(s) => {
            let s = s.to_str().map_err(map_lua)?.to_string();
            if s == "*" {
                Ok(ToolCapability::All)
            } else {
                Err(anyhow!(
                    "agent.tools string must be \"*\" or a table of names, got {s:?}"
                ))
            }
        }
        Value::Table(arr) => {
            let mut names = Vec::new();
            for entry in arr.sequence_values::<String>() {
                names.push(entry.map_err(|e| anyhow!("tool entry must be a string: {e}"))?);
            }
            if names.is_empty() {
                Ok(ToolCapability::None)
            } else {
                Ok(ToolCapability::Named { names })
            }
        }
        other => Err(anyhow!(
            "agent.tools must be a table or \"*\", got {:?}",
            other.type_name()
        )),
    }
}

fn parse_agent_permission(tbl: &Table) -> Result<AgentPermissionDefaults> {
    match tbl.get::<Value>("permission").map_err(map_lua)? {
        Value::Nil => Ok(AgentPermissionDefaults::default()),
        Value::Table(p) => Ok(AgentPermissionDefaults {
            mode: opt_string(&p, "mode")?,
            combine_with_parent: parse_combine(&p)?,
            approvals: parse_approvals(&p)?,
        }),
        other => Err(anyhow!(
            "agent.permission must be a table, got {:?}",
            other.type_name()
        )),
    }
}

fn parse_combine(p: &Table) -> Result<PermissionCombineMode> {
    match opt_string(p, "combine_with_parent")?.as_deref() {
        None => Ok(PermissionCombineMode::Veto),
        Some("veto") => Ok(PermissionCombineMode::Veto),
        Some(other) => Err(anyhow!(
            "permission.combine_with_parent must be \"veto\", got {other:?}"
        )),
    }
}

fn parse_approvals(p: &Table) -> Result<ApprovalRouting> {
    match opt_string(p, "approvals")?.as_deref() {
        None => Ok(ApprovalRouting::Bubble),
        Some("bubble") => Ok(ApprovalRouting::Bubble),
        Some("local") => Ok(ApprovalRouting::Local),
        Some(other) => Err(anyhow!(
            "permission.approvals must be \"bubble\" or \"local\", got {other:?}"
        )),
    }
}

fn parse_spawn_capability(tbl: &Table) -> Result<SpawnCapability> {
    match tbl.get::<Value>("spawn").map_err(map_lua)? {
        Value::Nil => Ok(SpawnCapability::default()),
        Value::Table(s) => {
            let max_depth = opt_u32(&s, "max_depth")?.unwrap_or(0);
            let max_depth = u8::try_from(max_depth)
                .map_err(|_| anyhow!("spawn.max_depth is at most 255, got {max_depth}"))?;
            let allow = match s.get::<Value>("allow").map_err(map_lua)? {
                Value::Nil => SpawnAllowList::None,
                Value::String(str_v) => {
                    let st = str_v.to_str().map_err(map_lua)?.to_string();
                    if st == "*" {
                        SpawnAllowList::All
                    } else {
                        return Err(anyhow!(
                            "spawn.allow string must be \"*\" or a table, got {st:?}"
                        ));
                    }
                }
                Value::Table(arr) => {
                    let mut names = Vec::new();
                    for v in arr.sequence_values::<String>() {
                        names.push(v.map_err(|e| anyhow!("spawn.allow entry: {e}"))?);
                    }
                    if names.is_empty() {
                        SpawnAllowList::None
                    } else {
                        SpawnAllowList::Named { names }
                    }
                }
                other => {
                    return Err(anyhow!(
                        "spawn.allow must be a table or \"*\", got {:?}",
                        other.type_name()
                    ));
                }
            };
            Ok(SpawnCapability { allow, max_depth })
        }
        other => Err(anyhow!(
            "agent.spawn must be a table, got {:?}",
            other.type_name()
        )),
    }
}

/// The per-run limits of an agent (`limits = { max_turns = 40 }`). A
/// `max_turns` of zero or less, or a non-integer, is an error: a cap of
/// zero could only ever refuse.
fn parse_agent_limits(tbl: &Table) -> Result<AgentLimits> {
    match tbl.get::<Value>("limits").map_err(map_lua)? {
        Value::Nil => Ok(AgentLimits::default()),
        Value::Table(l) => {
            for pair in l.pairs::<String, Value>() {
                let (name, _) = pair.map_err(map_lua)?;
                if name != "max_turns" {
                    return Err(anyhow!("unknown agent limit {name:?}, expected max_turns"));
                }
            }
            let max_turns = match l.get::<Value>("max_turns").map_err(map_lua)? {
                Value::Nil => None,
                Value::Integer(n) if n >= 1 && n <= u32::MAX as i64 => Some(n as u32),
                other => {
                    return Err(anyhow!(
                        "limits.max_turns must be a whole number in 1..4294967295, got {:?}",
                        other
                    ));
                }
            };
            Ok(AgentLimits { max_turns })
        }
        other => Err(anyhow!(
            "agent.limits must be a table, got {:?}",
            other.type_name()
        )),
    }
}

fn parse_agent_context(tbl: &Table) -> Result<AgentContext> {
    match tbl.get::<Value>("context").map_err(map_lua)? {
        Value::Nil => Ok(AgentContext::default()),
        Value::String(s) => {
            let word = s.to_str().map_err(map_lua)?.to_string();
            match word.as_str() {
                "task" => Ok(AgentContext::Task),
                "fork" => Ok(AgentContext::Fork),
                other => Err(anyhow!(
                    "agent.context must be \"task\" or \"fork\", got {other:?}"
                )),
            }
        }
        Value::Table(_) => Err(anyhow!(
            "agent.context is one string now, not a table: write context = \"fork\""
        )),
        other => Err(anyhow!(
            "agent.context must be the string \"task\" or \"fork\", got {:?}",
            other.type_name()
        )),
    }
}

fn parse_team_template(name: &str, tbl: &Table) -> Result<TeamTemplateDefinition> {
    let label = opt_string(tbl, "label")?.unwrap_or_else(|| name.to_string());
    let description = opt_string(tbl, "description")?;
    let lead = opt_string(tbl, "lead")?;

    let members = match tbl.get::<Value>("members").map_err(map_lua)? {
        Value::Nil => Vec::new(),
        Value::Table(arr) => {
            let mut out = Vec::new();
            for pair in arr.sequence_values::<Table>() {
                let m = pair.map_err(|e| anyhow!("members entry: {e}"))?;
                let agent = opt_string(&m, "agent")?
                    .ok_or_else(|| anyhow!("team_template member.agent is required"))?;
                let count = opt_u32(&m, "count")?.unwrap_or(1);
                let count = u16::try_from(count).map_err(|_| {
                    anyhow!("team_template member.count is at most 65535, got {count}")
                })?;
                let member_name = opt_string(&m, "name")?;
                out.push(TeamTemplateMember {
                    name: member_name,
                    agent,
                    count,
                });
            }
            out
        }
        other => {
            return Err(anyhow!(
                "team_template.members must be a table, got {:?}",
                other.type_name()
            ));
        }
    };

    let policy = parse_team_policy(tbl)?;
    let pipeline = opt_string(tbl, "pipeline")?;

    Ok(TeamTemplateDefinition {
        name: name.to_string(),
        label,
        description,
        lead,
        members,
        policy,
        pipeline,
    })
}

fn parse_team_policy(tbl: &Table) -> Result<TeamPolicy> {
    match tbl.get::<Value>("policy").map_err(map_lua)? {
        Value::Nil => Ok(TeamPolicy::default()),
        Value::Table(p) => {
            let concurrency = opt_u32(&p, "concurrency")?.unwrap_or(1) as usize;
            let failure = parse_failure(&p)?;
            let shared_context = match p.get::<Value>("shared_context").map_err(map_lua)? {
                Value::Nil => true,
                Value::Boolean(b) => b,
                other => {
                    return Err(anyhow!(
                        "policy.shared_context must be boolean, got {:?}",
                        other.type_name()
                    ));
                }
            };
            Ok(TeamPolicy {
                concurrency,
                failure,
                shared_context,
            })
        }
        other => Err(anyhow!(
            "team_template.policy must be a table, got {:?}",
            other.type_name()
        )),
    }
}

fn parse_failure(p: &Table) -> Result<FailurePolicy> {
    match opt_string(p, "failure")?.as_deref() {
        None | Some("fail_fast") => Ok(FailurePolicy::FailFast),
        Some("collect") => Ok(FailurePolicy::Collect),
        Some(other) => Err(anyhow!(
            "policy.failure must be \"fail_fast\" or \"collect\", got {other:?}"
        )),
    }
}

fn parse_pipeline(name: &str, tbl: &Table) -> Result<PipelineDefinition> {
    let label = opt_string(tbl, "label")?.unwrap_or_else(|| name.to_string());

    let inputs = match tbl.get::<Value>("inputs").map_err(map_lua)? {
        Value::Nil => Vec::new(),
        Value::Table(arr) => {
            let mut out = Vec::new();
            for pair in arr.sequence_values::<Table>() {
                let i = pair.map_err(|e| anyhow!("inputs entry: {e}"))?;
                let input_name = opt_string(&i, "name")?
                    .ok_or_else(|| anyhow!("pipeline input.name is required"))?;
                let kind = match opt_string(&i, "type")?.as_deref() {
                    None | Some("string") => PipelineInputKind::String,
                    Some("json") => PipelineInputKind::Json,
                    Some(other) => {
                        return Err(anyhow!(
                            "pipeline input.type must be \"string\" or \"json\", got {other:?}"
                        ));
                    }
                };
                let required = match i.get::<Value>("required").map_err(map_lua)? {
                    Value::Nil => false,
                    Value::Boolean(b) => b,
                    other => {
                        return Err(anyhow!(
                            "input.required must be boolean, got {:?}",
                            other.type_name()
                        ));
                    }
                };
                out.push(PipelineInput {
                    name: input_name,
                    kind,
                    required,
                });
            }
            out
        }
        other => {
            return Err(anyhow!(
                "pipeline.inputs must be a table, got {:?}",
                other.type_name()
            ));
        }
    };

    let nodes = match tbl.get::<Value>("nodes").map_err(map_lua)? {
        Value::Nil => std::collections::BTreeMap::new(),
        Value::Table(t) => {
            let mut map = std::collections::BTreeMap::new();
            for pair in t.pairs::<String, Table>() {
                let (node_name, node_tbl) = pair.map_err(|e| anyhow!("nodes entry: {e}"))?;
                let agent = opt_string(&node_tbl, "agent")?
                    .ok_or_else(|| anyhow!("pipeline node.agent is required"))?;
                let waits_for = match node_tbl.get::<Value>("waits_for").map_err(map_lua)? {
                    Value::Nil => Vec::new(),
                    Value::Table(arr) => {
                        let mut w = Vec::new();
                        for v in arr.sequence_values::<String>() {
                            w.push(v.map_err(|e| anyhow!("waits_for entry: {e}"))?);
                        }
                        w
                    }
                    other => {
                        return Err(anyhow!(
                            "node.waits_for must be a table, got {:?}",
                            other.type_name()
                        ));
                    }
                };
                let task = match node_tbl.get::<Value>("task").map_err(map_lua)? {
                    Value::String(s) => PipelineTaskTemplate::Text {
                        text: s.to_str().map_err(map_lua)?.to_string(),
                    },
                    Value::Function(_) => PipelineTaskTemplate::LuaFunction {
                        name: format!("pipeline.{name}.{node_name}.task"),
                    },
                    Value::Nil => PipelineTaskTemplate::Text {
                        text: String::new(),
                    },
                    other => {
                        return Err(anyhow!(
                            "node.task must be a string or function, got {:?}",
                            other.type_name()
                        ));
                    }
                };
                map.insert(
                    node_name,
                    PipelineNode {
                        agent,
                        waits_for,
                        task,
                    },
                );
            }
            map
        }
        other => {
            return Err(anyhow!(
                "pipeline.nodes must be a table, got {:?}",
                other.type_name()
            ));
        }
    };

    let policy = match tbl.get::<Value>("policy").map_err(map_lua)? {
        Value::Nil => PipelinePolicy::default(),
        Value::Table(p) => PipelinePolicy {
            concurrency: opt_u32(&p, "concurrency")?.unwrap_or(1) as usize,
            failure: parse_failure(&p)?,
        },
        other => {
            return Err(anyhow!(
                "pipeline.policy must be a table, got {:?}",
                other.type_name()
            ));
        }
    };

    Ok(PipelineDefinition {
        name: name.to_string(),
        label,
        inputs,
        nodes,
        policy,
    })
}

// ---------------------------------------------------------------------------
// Patch (deep-merge maps, replace arrays)
// ---------------------------------------------------------------------------

/// The agent `current` with `patch` applied. The fields that hold plain data
/// (`model`, `permission`, `context`, `limits`, `label`, `description`,
/// `spawn.max_depth`) merge into the definition. `prompt`, `tools`,
/// `spawn.allow` and `output_schema` are replaced with the value the patch
/// gives, read as a registration reads it — a schema replaces a schema, it
/// never merges into one.
pub(super) fn apply_agent_patch_table(
    lua: &Lua,
    current: &AgentDefinition,
    patch: &Table,
) -> Result<AgentDefinition> {
    let mut merged = serde_json::to_value(current)?;
    let mut patch_json = serde_json::Map::new();
    let mut replaced_prompt = None;
    let mut replaced_tools = None;
    let mut replaced_allow = None;
    let mut replaced_output_schema = None;
    let mut replaced_isolation = None;
    for pair in patch.pairs::<Value, Value>() {
        let (key, value) = pair.map_err(map_lua)?;
        let Value::String(key) = &key else {
            return Err(anyhow!("agent.patch: a key of the patch is not a name"));
        };
        let key = key.to_str().map_err(map_lua)?.to_string();
        match key.as_str() {
            "prompt" => {
                let holder = lua.create_table().map_err(map_lua)?;
                holder.set("prompt", value).map_err(map_lua)?;
                replaced_prompt = Some(parse_agent_prompt(lua, &current.name, &holder)?);
            }
            "tools" => {
                let holder = lua.create_table().map_err(map_lua)?;
                holder.set("tools", value).map_err(map_lua)?;
                replaced_tools = Some(parse_tool_capability(&holder)?);
            }
            "output_schema" => {
                let holder = lua.create_table().map_err(map_lua)?;
                holder.set("output_schema", value).map_err(map_lua)?;
                replaced_output_schema = Some(parse_output_schema(&holder)?);
            }
            "isolation" => {
                let holder = lua.create_table().map_err(map_lua)?;
                holder.set("isolation", value).map_err(map_lua)?;
                replaced_isolation = Some(parse_isolation(&holder)?);
            }
            "spawn" => {
                let Value::Table(spawn) = value else {
                    return Err(anyhow!("agent.spawn must be a table"));
                };
                let mut rest = serde_json::Map::new();
                for pair in spawn.pairs::<Value, Value>() {
                    let (key, value) = pair.map_err(map_lua)?;
                    let Value::String(key) = &key else {
                        return Err(anyhow!("agent.spawn has a key that is not a name"));
                    };
                    let key = key.to_str().map_err(map_lua)?.to_string();
                    if key == "allow" {
                        let holder = lua.create_table().map_err(map_lua)?;
                        holder.set("allow", value).map_err(map_lua)?;
                        let wrap = lua.create_table().map_err(map_lua)?;
                        wrap.set("spawn", holder).map_err(map_lua)?;
                        replaced_allow = Some(parse_spawn_capability(&wrap)?.allow);
                    } else {
                        rest.insert(
                            key,
                            rb_lua::json::from_lua(&value)
                                .map_err(|e| anyhow!("agent.patch: {e}"))?,
                        );
                    }
                }
                patch_json.insert("spawn".to_string(), serde_json::Value::Object(rest));
            }
            _ => {
                patch_json.insert(
                    key,
                    rb_lua::json::from_lua(&value).map_err(|e| anyhow!("agent.patch: {e}"))?,
                );
            }
        }
    }
    deep_merge(&mut merged, serde_json::Value::Object(patch_json));
    let mut updated: AgentDefinition = serde_json::from_value(merged)?;
    if let Some(prompt) = replaced_prompt {
        updated.prompt = prompt;
    }
    if let Some(tools) = replaced_tools {
        updated.tools = tools;
    }
    if let Some(allow) = replaced_allow {
        updated.spawn.allow = allow;
    }
    if let Some(schema) = replaced_output_schema {
        updated.output_schema = schema;
    }
    if let Some(isolation) = replaced_isolation {
        updated.isolation = isolation;
    }
    // A patch may turn an agent into a fork only when the merged definition
    // kept none of what a fork may not name.
    if updated.context == AgentContext::Fork
        && (updated.prompt
            != AgentPrompt::Text {
                text: String::new(),
            }
            || updated.tools != ToolCapability::None
            || updated.model != AgentModelDefaults::default())
    {
        return Err(anyhow!(
            "a fork agent may not set prompt, tools or model: it keeps its parent's. \
             Register a fork with none of them."
        ));
    }
    Ok(updated)
}

fn deep_merge(target: &mut serde_json::Value, patch: serde_json::Value) {
    match (target, patch) {
        (serde_json::Value::Object(t_map), serde_json::Value::Object(p_map)) => {
            for (k, v) in p_map {
                deep_merge(t_map.entry(k).or_insert(serde_json::Value::Null), v);
            }
        }
        (slot, replacement) => {
            *slot = replacement;
        }
    }
}

// ---------------------------------------------------------------------------
// Rust → Lua view tables
// ---------------------------------------------------------------------------

pub(super) fn agent_to_table<'lua>(lua: &'lua Lua, agent: &AgentDefinition) -> mlua::Result<Table>
where
    'lua: 'lua,
{
    let t = lua.create_table()?;
    t.set("name", agent.name.clone())?;
    t.set("label", agent.label.clone())?;
    t.set("description", agent.description.clone())?;
    match &agent.prompt {
        AgentPrompt::Text { text } => t.set("prompt", text.clone())?,
        // The function itself, so a patch that hands the copy back keeps it.
        AgentPrompt::LuaFunction { name } => {
            match super::api::prompt::PromptApi::of(lua)
                .and_then(|prompts| prompts.agent_prompt_function(lua, name))
            {
                Some(function) => t.set("prompt", function)?,
                None => t.set("prompt", format!("<lua function:{name}>"))?,
            }
        }
    }

    let model = lua.create_table()?;
    if let Some(p) = &agent.model.provider {
        model.set("provider", p.clone())?;
    }
    if let Some(n) = &agent.model.name {
        model.set("name", n.clone())?;
    }
    if let Some(temp) = agent.model.temperature {
        model.set("temperature", temp)?;
    }
    if let Some(mt) = agent.model.max_tokens {
        model.set("max_tokens", mt)?;
    }
    if let Some(effort) = agent.model.reasoning_effort {
        model.set("reasoning_effort", effort.as_str())?;
    }
    t.set("model", model)?;

    match &agent.tools {
        ToolCapability::All => t.set("tools", "*")?,
        ToolCapability::None => {
            let arr = lua.create_table()?;
            t.set("tools", arr)?;
        }
        ToolCapability::Named { names } => {
            let arr = lua.create_table()?;
            for (i, n) in names.iter().enumerate() {
                arr.set(i + 1, n.clone())?;
            }
            t.set("tools", arr)?;
        }
    }

    let permission = lua.create_table()?;
    if let Some(mode) = &agent.permission.mode {
        permission.set("mode", mode.clone())?;
    }
    permission.set("combine_with_parent", "veto")?;
    permission.set(
        "approvals",
        match agent.permission.approvals {
            ApprovalRouting::Bubble => "bubble",
            ApprovalRouting::Local => "local",
        },
    )?;
    t.set("permission", permission)?;

    let spawn = lua.create_table()?;
    spawn.set("max_depth", agent.spawn.max_depth as u32)?;
    match &agent.spawn.allow {
        SpawnAllowList::All => spawn.set("allow", "*")?,
        SpawnAllowList::None => {
            spawn.set("allow", lua.create_table()?)?;
        }
        SpawnAllowList::Named { names } => {
            let arr = lua.create_table()?;
            for (i, n) in names.iter().enumerate() {
                arr.set(i + 1, n.clone())?;
            }
            spawn.set("allow", arr)?;
        }
    }
    t.set("spawn", spawn)?;

    if let Some(schema) = &agent.output_schema {
        t.set("output_schema", rb_lua::json::to_lua(lua, schema)?)?;
    }

    t.set(
        "context",
        match agent.context {
            AgentContext::Task => "task",
            AgentContext::Fork => "fork",
        },
    )?;

    let limits = lua.create_table()?;
    if let Some(max_turns) = agent.limits.max_turns {
        limits.set("max_turns", max_turns)?;
    }
    t.set("limits", limits)?;

    t.set("isolation", agent.isolation.label())?;

    Ok(t)
}

fn team_template_to_table<'lua>(
    lua: &'lua Lua,
    tmpl: &TeamTemplateDefinition,
) -> mlua::Result<Table>
where
    'lua: 'lua,
{
    let t = lua.create_table()?;
    t.set("name", tmpl.name.clone())?;
    t.set("label", tmpl.label.clone())?;
    if let Some(desc) = &tmpl.description {
        t.set("description", desc.clone())?;
    }
    if let Some(lead) = &tmpl.lead {
        t.set("lead", lead.clone())?;
    }
    if let Some(pipeline) = &tmpl.pipeline {
        t.set("pipeline", pipeline.clone())?;
    }

    let members = lua.create_table()?;
    for (i, m) in tmpl.members.iter().enumerate() {
        let entry = lua.create_table()?;
        if let Some(n) = &m.name {
            entry.set("name", n.clone())?;
        }
        entry.set("agent", m.agent.clone())?;
        entry.set("count", m.count as u32)?;
        members.set(i + 1, entry)?;
    }
    t.set("members", members)?;

    let policy = lua.create_table()?;
    policy.set("concurrency", tmpl.policy.concurrency as u32)?;
    policy.set(
        "failure",
        match tmpl.policy.failure {
            FailurePolicy::FailFast => "fail_fast",
            FailurePolicy::Collect => "collect",
        },
    )?;
    policy.set("shared_context", tmpl.policy.shared_context)?;
    t.set("policy", policy)?;

    Ok(t)
}

fn pipeline_to_table<'lua>(lua: &'lua Lua, pipeline: &PipelineDefinition) -> mlua::Result<Table>
where
    'lua: 'lua,
{
    let t = lua.create_table()?;
    t.set("name", pipeline.name.clone())?;
    t.set("label", pipeline.label.clone())?;

    let inputs = lua.create_table()?;
    for (i, input) in pipeline.inputs.iter().enumerate() {
        let entry = lua.create_table()?;
        entry.set("name", input.name.clone())?;
        entry.set(
            "type",
            match input.kind {
                PipelineInputKind::String => "string",
                PipelineInputKind::Json => "json",
            },
        )?;
        entry.set("required", input.required)?;
        inputs.set(i + 1, entry)?;
    }
    t.set("inputs", inputs)?;

    let nodes = lua.create_table()?;
    for (name, node) in pipeline.nodes.iter() {
        let entry = lua.create_table()?;
        entry.set("agent", node.agent.clone())?;
        let waits = lua.create_table()?;
        for (i, w) in node.waits_for.iter().enumerate() {
            waits.set(i + 1, w.clone())?;
        }
        entry.set("waits_for", waits)?;
        match &node.task {
            PipelineTaskTemplate::Text { text } => entry.set("task", text.clone())?,
            PipelineTaskTemplate::LuaFunction { name: fn_name } => {
                entry.set("task", format!("<lua function:{fn_name}>"))?
            }
        }
        nodes.set(name.clone(), entry)?;
    }
    t.set("nodes", nodes)?;

    let policy = lua.create_table()?;
    policy.set("concurrency", pipeline.policy.concurrency as u32)?;
    policy.set(
        "failure",
        match pipeline.policy.failure {
            FailurePolicy::FailFast => "fail_fast",
            FailurePolicy::Collect => "collect",
        },
    )?;
    t.set("policy", policy)?;

    Ok(t)
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn opt_string(tbl: &Table, key: &str) -> Result<Option<String>> {
    match tbl.get::<Value>(key).map_err(map_lua)? {
        Value::Nil => Ok(None),
        Value::String(s) => Ok(Some(s.to_str().map_err(map_lua)?.to_string())),
        other => Err(anyhow!(
            "{key} must be a string, got {:?}",
            other.type_name()
        )),
    }
}

fn opt_reasoning_effort(tbl: &Table) -> Result<Option<ReasoningEffort>> {
    let Some(name) = opt_string(tbl, "reasoning_effort")? else {
        return Ok(None);
    };
    ReasoningEffort::parse(&name).map(Some).ok_or_else(|| {
        anyhow!(
            "model.reasoning_effort must be one of off, low, medium, high, xhigh, max; got {name:?}"
        )
    })
}

fn opt_f32(tbl: &Table, key: &str) -> Result<Option<f32>> {
    match tbl.get::<Value>(key).map_err(map_lua)? {
        Value::Nil => Ok(None),
        Value::Number(n) => Ok(Some(n as f32)),
        Value::Integer(i) => Ok(Some(i as f32)),
        other => Err(anyhow!(
            "{key} must be a number, got {:?}",
            other.type_name()
        )),
    }
}

fn opt_u32(tbl: &Table, key: &str) -> Result<Option<u32>> {
    match tbl.get::<Value>(key).map_err(map_lua)? {
        Value::Nil => Ok(None),
        Value::Integer(i) if i >= 0 => u32::try_from(i)
            .map(Some)
            .map_err(|_| anyhow!("{key} is too large: {i}")),
        Value::Number(n) if n >= 0.0 && n.fract() == 0.0 && n <= f64::from(u32::MAX) => {
            Ok(Some(n as u32))
        }
        other => Err(anyhow!(
            "{key} must be a non-negative integer, got {:?}",
            other.type_name()
        )),
    }
}

fn map_lua(e: mlua::Error) -> anyhow::Error {
    anyhow!("{e}")
}

fn rt_err(e: anyhow::Error) -> mlua::Error {
    mlua::Error::RuntimeError(e.to_string())
}

fn lock_err<E: std::fmt::Display>(e: E) -> mlua::Error {
    mlua::Error::RuntimeError(format!("agents registry lock poisoned: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fresh() -> (Lua, Arc<Mutex<AgentsRegistry>>) {
        let lua = Lua::new();
        let registry = Arc::new(Mutex::new(AgentsRegistry::default()));
        register_agents_api(&lua, registry.clone()).unwrap();
        (lua, registry)
    }

    #[test]
    fn team_template_register_and_clear() {
        let (lua, reg) = fresh();
        lua.load(
            r#"
            rb.team_template.register("solo", {
              members = { { agent = "explore" } },
            })
        "#,
        )
        .exec()
        .expect("register ok");
        assert_eq!(reg.lock().unwrap().list_team_templates().len(), 1);

        lua.load(r#"rb.team_template.clear_all()"#)
            .exec()
            .expect("clear ok");
        assert!(reg.lock().unwrap().list_team_templates().is_empty());
    }

    #[test]
    fn pipeline_register_with_nodes_and_dependencies() {
        let (lua, reg) = fresh();
        lua.load(
            r#"
            rb.pipeline.register("explore-plan", {
              inputs = { { name = "task", type = "string", required = true } },
              nodes = {
                explore = { agent = "explore", task = "look at code" },
                plan = { agent = "planner", waits_for = { "explore" }, task = "draft plan" },
              },
              policy = { concurrency = 2, failure = "fail_fast" },
            })
        "#,
        )
        .exec()
        .expect("register ok");

        let p = reg
            .lock()
            .unwrap()
            .get_pipeline("explore-plan")
            .cloned()
            .unwrap();
        assert_eq!(p.nodes.len(), 2);
        assert_eq!(
            p.nodes.get("plan").unwrap().waits_for,
            vec!["explore".to_string()]
        );
        assert_eq!(p.policy.concurrency, 2);
        assert_eq!(p.policy.failure, FailurePolicy::FailFast);
    }
}
