//! `rb.agents` (`lua-api.md` 8): the agent definitions of a session.
//!
//! The registry is `rb_agent::agents::AgentsRegistry`. This binding adds
//! who registered each agent and who patched it, which `rb.agents.list` and
//! the load-time conflict check read.

use super::super::agents_api::{agent_to_table, apply_agent_patch_table, parse_agent};
use super::authority::{Caller, record_override};
use super::skills::registering_owner;
use mlua::{Lua, Table, Value};
use rb_agent::agents::{AgentDefinition, AgentsRegistry, MarkdownOptions, parse_agent_markdown};
use rb_lua::attribution::Owner;
use rb_lua::doc::{FnDoc, Phase, VmKind, bind};
use rb_schema::plugin::GrantKind;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

/// Who stands behind one agent.
#[derive(Clone, Debug, Default)]
struct Meta {
    owner: String,
    /// The owners that patched it, in order, once each.
    patched_by: Vec<String>,
    /// The plugin that patched each of the fields two plugins may not both
    /// change.
    claimed: BTreeMap<&'static str, String>,
    /// The spawn backend the agent runs its children on (`rb.spawn`).
    backend: Option<String>,
}

/// The fields one plugin at a time may change (plugins 3.5): two plugins
/// that both replaced a prompt or a tool list would leave the result to
/// load order.
const EXCLUSIVE: &[&str] = &["prompt", "tools"];

#[derive(Clone)]
pub struct AgentsApi {
    registry: Arc<Mutex<AgentsRegistry>>,
    meta: Arc<Mutex<BTreeMap<String, Meta>>>,
}

impl AgentsApi {
    pub fn new(registry: Arc<Mutex<AgentsRegistry>>) -> Self {
        Self {
            registry,
            meta: Arc::new(Mutex::new(BTreeMap::new())),
        }
    }

    /// Register an agent a plugin file declared, as `owner`.
    pub fn register_loaded(&self, agent: AgentDefinition, owner: &str) -> Result<(), String> {
        self.set(agent, owner).map_err(|e| e.to_string())
    }

    fn set(&self, agent: AgentDefinition, owner: &str) -> anyhow::Result<()> {
        let name = agent.name.clone();
        self.registry
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .register_agent(agent)?;
        self.meta.lock().unwrap_or_else(|e| e.into_inner()).insert(
            name,
            Meta {
                owner: owner.to_string(),
                ..Meta::default()
            },
        );
        Ok(())
    }

    /// The spawn backend agent `name` asked for, when it did.
    pub fn backend_of(&self, name: &str) -> Option<String> {
        self.meta
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(name)
            .and_then(|meta| meta.backend.clone())
    }

    fn set_backend(&self, name: &str, backend: Option<String>) {
        if let Some(meta) = self
            .meta
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(name)
        {
            meta.backend = backend;
        }
    }

    /// Every field of an agent that another owner patched, by agent.
    pub fn patches(&self) -> Vec<rb_schema::prompt::AgentPatchInfo> {
        let meta = lock(&self.meta);
        let mut out = Vec::new();
        for (agent, entry) in meta.iter() {
            for (field, by) in &entry.claimed {
                out.push(rb_schema::prompt::AgentPatchInfo {
                    agent: agent.clone(),
                    field: field.to_string(),
                    patched_by: by.clone(),
                });
            }
            for by in &entry.patched_by {
                if !entry.claimed.values().any(|claimed| claimed == by) {
                    out.push(rb_schema::prompt::AgentPatchInfo {
                        agent: agent.clone(),
                        field: "*".to_string(),
                        patched_by: by.clone(),
                    });
                }
            }
        }
        out
    }

    fn meta_of(&self, name: &str) -> Meta {
        self.meta
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(name)
            .cloned()
            .unwrap_or_else(|| Meta {
                owner: "host".to_string(),
                ..Meta::default()
            })
    }
}

/// The `backend` an agent spec table names, when it names one.
fn backend_of_spec(function: &str, spec: &Table) -> mlua::Result<Option<String>> {
    match spec.get::<Value>("backend")? {
        Value::Nil => Ok(None),
        Value::String(name) => {
            let name = name.to_str()?.to_string();
            let valid = (1..=64).contains(&name.len())
                && name.bytes().all(|b| {
                    b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'.' | b'-')
                });
            if valid {
                Ok(Some(name))
            } else {
                Err(err(
                    function,
                    "backend is a backend name: 1 to 64 of a-z, 0-9, _, . and -",
                ))
            }
        }
        _ => Err(err(function, "backend must be a string")),
    }
}

fn err(function: &str, reason: impl std::fmt::Display) -> mlua::Error {
    mlua::Error::RuntimeError(format!("{function}: {reason}"))
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// Whether `owner` may change or remove what `by` registered: its own, and
/// anything for the user's and the project's files.
fn may_touch(owner: &str, by: &Owner) -> bool {
    owner == by.key() || matches!(by, Owner::User | Owner::Project)
}

/// Check that the caller may change agent `name`, which another owner may
/// hold: a plugin needs the `agent_patch` grant naming it (plugins 6.4).
/// Records the override.
fn claim(lua: &Lua, api: &AgentsApi, what: &str, name: &str) -> mlua::Result<()> {
    if lock(&api.registry).get_agent(name).is_none() {
        return Ok(());
    }
    let caller = Caller::registering(lua, what)?;
    let holder = api.meta_of(name).owner;
    let by = match caller.key().as_str() {
        "host" => "user".to_string(),
        other => other.to_string(),
    };
    if holder == by {
        return Ok(());
    }
    if let Some(plugin) = caller.lacking(lua, GrantKind::AgentPatch, Some(name)) {
        return Err(err(
            what,
            format!(
                "plugin {plugin} changes agent {name}, which {holder} registered: that needs the \
                 agent_patch grant naming it"
            ),
        ));
    }
    if let Some(plugin) = caller.plugin() {
        record_override(lua, plugin, "agents", name, &holder);
    }
    Ok(())
}

pub fn install(lua: &Lua, api: &AgentsApi) -> mlua::Result<()> {
    let namespace = super::super::namespace(lua, "agents")?;
    let session = &[VmKind::Session];

    let state = api.clone();
    bind(
        lua,
        &namespace,
        FnDoc::sig(
            "rb.agents.register",
            "fun(name: string, spec: table)",
            "Register an agent definition. The same name replaces it, and the caller becomes its \
             owner. `backend` names the spawn backend its children run on (default: the session's). \
             `context = \"fork\"` makes a fork agent, which continues the parent's context and may \
             set no `prompt`, `tools` or `model` of its own.",
        )
        .phase(Phase::Reg)
        .vms(session),
        move |lua, (name, spec): (String, Table)| {
            const FN: &str = "rb.agents.register";
            let owner = registering_owner(lua, FN)?;
            let agent = parse_agent(lua, &name, &spec).map_err(|e| err(FN, e))?;
            let backend = backend_of_spec(FN, &spec)?;
            claim(lua, &state, FN, &name)?;
            state.set(agent, &owner.key()).map_err(|e| err(FN, e))?;
            state.set_backend(&name, backend);
            Ok(())
        },
    )?;

    let state = api.clone();
    bind(
        lua,
        &namespace,
        FnDoc::sig(
            "rb.agents.get",
            "fun(name: string): table?",
            "A snapshot of an agent definition with `owner` and `patched_by`, or nil when none is \
             registered by that name.",
        )
        .vms(session),
        move |lua, name: String| {
            let agent = lock(&state.registry).get_agent(&name).cloned();
            let Some(agent) = agent else {
                return Ok(Value::Nil);
            };
            let table = agent_to_table(lua, &agent)?;
            let meta = state.meta_of(&name);
            table.set("owner", meta.owner)?;
            table.set("patched_by", lua.create_sequence_from(meta.patched_by)?)?;
            table.set("backend", meta.backend)?;
            Ok(Value::Table(table))
        },
    )?;

    let state = api.clone();
    bind(
        lua,
        &namespace,
        FnDoc::sig(
            "rb.agents.patch",
            "fun(name: string, patch: table|fun(spec: table): table)",
            "Change fields of a registered agent. A table patch merges `model`, `permission` and \
             `context`, and replaces `prompt`, `tools` and `spawn.allow` with the value it gives. A \
             function gets a copy of the definition and returns the new one. The caller is recorded \
             in `patched_by`. Two plugins that both change one agent's `prompt`, or both its `tools`, \
             fail to load, and the error names both.",
        )
        .phase(Phase::Reg)
        .vms(session),
        move |lua, (name, patch): (String, Value)| {
            const FN: &str = "rb.agents.patch";
            let owner = registering_owner(lua, FN)?;
            let current = lock(&state.registry)
                .get_agent(&name)
                .cloned()
                .ok_or_else(|| err(FN, format!("unknown agent {name}")))?;
            claim(lua, &state, FN, &name)?;
            let mut backend = state.backend_of(&name);
            let patched = match patch {
                Value::Table(table) => {
                    if table.contains_key("backend")? {
                        backend = backend_of_spec(FN, &table)?;
                    }
                    apply_agent_patch_table(lua, &current, &table).map_err(|e| err(FN, e))?
                }
                Value::Function(function) => {
                    let view = agent_to_table(lua, &current)?;
                    view.set("backend", backend.clone())?;
                    let result: Table = function.call(view)?;
                    backend = backend_of_spec(FN, &result)?;
                    parse_agent(lua, &name, &result).map_err(|e| err(FN, e))?
                }
                other => {
                    return Err(err(
                        FN,
                        format!("the patch is a table or a function, not {}", other.type_name()),
                    ));
                }
            };
            let mut patched = patched;
            patched.name = name.clone();
            let mut touched: Vec<&'static str> = Vec::new();
            if patched.prompt != current.prompt {
                touched.push("prompt");
            }
            if patched.tools != current.tools {
                touched.push("tools");
            }
            let who = owner.key();
            {
                let mut meta = lock(&state.meta);
                let entry = meta.entry(name.clone()).or_insert_with(|| Meta {
                    owner: "host".to_string(),
                    ..Meta::default()
                });
                for field in touched.iter().filter(|f| EXCLUSIVE.contains(f)) {
                    if let Some(first) = entry.claimed.get(field)
                        && *first != who
                        && first.starts_with("plugin:")
                        && who.starts_with("plugin:")
                    {
                        return Err(err(
                            FN,
                            format!(
                                "agent {name}: the {field} was changed by {first} and by {who}. \
                                 Only one plugin may change it"
                            ),
                        ));
                    }
                }
                for field in touched.iter().filter(|f| EXCLUSIVE.contains(f)) {
                    entry.claimed.insert(field, who.clone());
                }
                if !entry.patched_by.contains(&who) {
                    entry.patched_by.push(who);
                }
            }
            lock(&state.registry)
                .register_agent(patched)
                .map_err(|e| err(FN, e))?;
            state.set_backend(&name, backend);
            Ok(())
        },
    )?;

    let state = api.clone();
    bind(
        lua,
        &namespace,
        FnDoc::sig(
            "rb.agents.list",
            "fun(): { name: string, owner: string, patched_by: string[], description: string? }[]",
            "The registered agents, with who registered each and who patched it.",
        )
        .vms(session),
        move |lua, ()| {
            let rows = lua.create_table()?;
            let agents = lock(&state.registry).list_agents();
            for (index, agent) in agents.into_iter().enumerate() {
                let meta = state.meta_of(&agent.name);
                let row = lua.create_table()?;
                row.set("name", agent.name)?;
                row.set("owner", meta.owner)?;
                row.set("patched_by", lua.create_sequence_from(meta.patched_by)?)?;
                if !agent.description.is_empty() {
                    row.set("description", agent.description)?;
                }
                rows.set(index + 1, row)?;
            }
            Ok(rows)
        },
    )?;

    let state = api.clone();
    bind(
        lua,
        &namespace,
        FnDoc::sig(
            "rb.agents.unregister",
            "fun(name: string)",
            "Remove an agent the caller registered. The user's and the project's files may remove \
             any.",
        )
        .phase(Phase::Reg)
        .vms(session),
        move |lua, name: String| {
            const FN: &str = "rb.agents.unregister";
            let owner = registering_owner(lua, FN)?;
            let meta = state.meta_of(&name);
            if !may_touch(&meta.owner, &owner) {
                return Err(err(
                    FN,
                    format!(
                        "agent {name} belongs to {}, not to {}",
                        meta.owner,
                        owner.key()
                    ),
                ));
            }
            // The registry has no removal of one entry: the rest go back.
            let mut registry = lock(&state.registry);
            let rest: Vec<AgentDefinition> = registry
                .list_agents()
                .into_iter()
                .filter(|agent| agent.name != name)
                .collect();
            registry.clear_agents();
            for agent in rest {
                registry.register_agent(agent).map_err(|e| err(FN, e))?;
            }
            lock(&state.meta).remove(&name);
            Ok(())
        },
    )?;

    let state = api.clone();
    bind(
        lua,
        &namespace,
        FnDoc::sig(
            "rb.agents.clear_all",
            "fun()",
            "Remove every agent. Only the user's and the project's files may.",
        )
        .phase(Phase::Reg)
        .vms(session),
        move |lua, ()| {
            const FN: &str = "rb.agents.clear_all";
            let owner = registering_owner(lua, FN)?;
            if owner.is_plugin() {
                return Err(err(FN, "only the user's and the project's files call it"));
            }
            lock(&state.registry).clear_agents();
            lock(&state.meta).clear();
            Ok(())
        },
    )?;

    let state = api.clone();
    bind(
        lua,
        &namespace,
        FnDoc::sig(
            "rb.agents.load_markdown",
            "fun(text: string, opts: { name: string?, tool_map: table<string, string>? }?): string",
            "Parse an agent written as Markdown, front matter for `name`, `description`, `tools` and \
             `model` and the body for the prompt, register it and return its name. A plugin's agent \
             is named `<plugin>:<name>`. `tool_map` renames the tools the file lists.",
        )
        .phase(Phase::Reg)
        .vms(session),
        move |lua, (text, opts): (String, Option<Table>)| {
            const FN: &str = "rb.agents.load_markdown";
            let owner = registering_owner(lua, FN)?;
            let mut options = MarkdownOptions {
                prefix: owner.plugin().map(str::to_string),
                ..MarkdownOptions::default()
            };
            if let Some(opts) = opts {
                for pair in opts.pairs::<Value, Value>() {
                    let (key, value) = pair?;
                    match (&key, value) {
                        (Value::String(key), Value::String(name)) if key.to_str()? == "name" => {
                            options.name = Some(name.to_str()?.to_string());
                        }
                        (Value::String(key), Value::Table(map)) if key.to_str()? == "tool_map" => {
                            for pair in map.pairs::<String, String>() {
                                let (from, to) = pair
                                    .map_err(|_| err(FN, "`tool_map` maps names to names"))?;
                                options.tool_map.insert(from, to);
                            }
                        }
                        (Value::String(key), _) => {
                            return Err(err(
                                FN,
                                format!("unknown or mistyped option `{}`", key.to_string_lossy()),
                            ));
                        }
                        _ => return Err(err(FN, "the options have a key that is not a name")),
                    }
                }
            }
            let loaded = parse_agent_markdown(&text, &options).map_err(|e| err(FN, e))?;
            let name = loaded.agent.name.clone();
            state
                .set(loaded.agent, &owner.key())
                .map_err(|e| err(FN, e))?;
            Ok(name)
        },
    )
}
