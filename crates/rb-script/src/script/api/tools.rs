//! `rb.tools` (`lua-api.md` 6): tools defined in Lua, and the registry that
//! holds them with the tools of data files.
//!
//! A tool registers while its owner's files load. It lives in the VM, by name
//! and layer: a plugin's in the plugin layer, the user's and the project's in
//! theirs. A name another layer holds, or a built-in, is taken only by
//! asking to replace it, and a plugin may ask only with the `tool_replace`
//! grant. After the load the registry freezes: the session takes its tools
//! once (`LuaHost::tool_overlay`), and a later `register` is refused until
//! `/reload` builds a fresh VM.

use super::fail;
use crate::script::tool_runner::{self, PluginFacts, ToolDef, ToolHost};
use crate::script::tool_spec::{LuaFns, ToolSpec};
use mlua::{Function, Lua, Table, Value};
use rb_lua::attribution::{self, Attribution, Owner};
use rb_lua::doc::{FnDoc, Phase, VmKind};
use rb_schema::plugin::{GrantKind, GrantStatus};
use rb_schema::registry::{Layer, Origin};
use rb_schema::tool::{Concurrency, ToolCategory, ToolEffect};
use rb_tools::Tool;
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

/// A tool a script cannot take the name of without replacing it: what it says
/// of itself, when it has a fixed descriptor.
pub struct Reserved {
    pub name: String,
    pub descriptor: Option<rb_schema::tool::ToolDescriptor>,
}

static HOST_TOOLS: std::sync::OnceLock<Vec<Reserved>> = std::sync::OnceLock::new();

/// The tools the host serves itself on top of the built-ins, which every
/// session gets. The host declares them once, before any VM loads; a later
/// call changes nothing.
pub fn declare_host_tools(tools: Vec<Reserved>) {
    let _ = HOST_TOOLS.set(tools);
}

/// The built-in tools of `rb_tools`, by name.
fn builtin() -> &'static [Reserved] {
    static BUILTIN: std::sync::OnceLock<Vec<Reserved>> = std::sync::OnceLock::new();
    BUILTIN.get_or_init(|| {
        let mut registry = rb_tools::ToolRegistry::new();
        rb_tools::builtin::register(&mut registry, rb_tools::skills::SkillRoots::default())
            .expect("the built-in tools have distinct names");
        rb_tools::ToolSet::snapshot(&registry)
            .iter()
            .map(|(name, tool)| Reserved {
                name: name.to_string(),
                descriptor: Some(tool.descriptor().clone()),
            })
            .collect()
    })
}

/// The built-in tools and the host's own, sorted by name.
pub fn reserved() -> Vec<&'static Reserved> {
    let builtin = builtin();
    let mut all: Vec<&'static Reserved> = builtin.iter().collect();
    if let Some(host) = HOST_TOOLS.get() {
        all.extend(
            host.iter()
                .filter(|tool| !builtin.iter().any(|b| b.name == tool.name)),
        );
    }
    all.sort_by(|a, b| a.name.cmp(&b.name));
    all
}

/// What the tools of a VM add to a session's tool set and take out of it.
#[derive(Default)]
pub struct Overlay {
    /// Each tool that takes the place of one of its name or joins the set.
    pub add: Vec<(String, Arc<dyn Tool>)>,
    /// Names that are not in the set: the tools the session turned off.
    pub remove: Vec<String>,
}

impl Overlay {
    pub fn is_empty(&self) -> bool {
        self.add.is_empty() && self.remove.is_empty()
    }
}

#[derive(Default)]
struct State {
    /// Each name's definitions, lowest layer first, at most one per layer.
    entries: BTreeMap<String, Vec<Arc<ToolDef>>>,
    /// Names the session turned off.
    disabled: BTreeSet<String>,
    /// Names `rb.opt.tools.disabled` turned off. Kept apart from `disabled`
    /// because a registration brings a name back there and the option must
    /// outlast it: the user's config has the last word.
    configured_disabled: BTreeSet<String>,
    frozen: bool,
}

/// The tools registered in one VM.
pub struct ToolsApi {
    host: Arc<ToolHost>,
    state: Mutex<State>,
}

/// Who is registering: the effective owner, and every owner whose authority
/// the call must pass (plugins 6.5).
pub struct Registrant {
    pub owner: Owner,
    pub checked: Vec<Owner>,
    /// Where the call came from, for the entry's origin.
    pub source: String,
}

impl Registrant {
    fn of(attribution: &Attribution, source: String) -> Self {
        // The host's own Lua acts as the user.
        let owner = match &attribution.owner {
            Owner::Host => Owner::User,
            other => other.clone(),
        };
        Self {
            owner,
            checked: attribution.checked().cloned().collect(),
            source,
        }
    }
}

fn layer_of(owner: &Owner) -> Layer {
    match owner {
        Owner::Plugin(_) => Layer::Plugin,
        Owner::Project => Layer::Project,
        Owner::User | Owner::Host => Layer::User,
    }
}

/// The owner as a model-facing and Lua-facing word: `plugin:<name>`, `user`,
/// `project`.
fn label(owner: &Owner) -> String {
    match owner {
        Owner::Host => "user".to_string(),
        other => other.key(),
    }
}

fn layer_word(layer: Layer) -> &'static str {
    match layer {
        Layer::Builtin => "builtin",
        Layer::Plugin => "plugin",
        Layer::User => "user",
        Layer::Project => "project",
        Layer::Injected => "injected",
        Layer::Session => "session",
    }
}

fn category_word(category: ToolCategory) -> &'static str {
    match category {
        ToolCategory::Read => "read",
        ToolCategory::Write => "write",
        ToolCategory::Execute => "execute",
        ToolCategory::Network => "network",
        ToolCategory::Other => "other",
    }
}

fn concurrency_word(concurrency: Concurrency) -> &'static str {
    match concurrency {
        Concurrency::Shared => "shared",
        Concurrency::Exclusive => "exclusive",
    }
}

impl ToolsApi {
    pub fn new(
        actor: crate::script::actor::ActorLink,
        bridge: Arc<super::host::Bridge>,
        callbacks: Arc<Mutex<rb_lua::CallbackTable>>,
    ) -> Self {
        Self {
            host: Arc::new(ToolHost {
                actor,
                callbacks,
                bridge,
                plugins: Mutex::new(BTreeMap::new()),
            }),
            state: Mutex::new(State::default()),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Tell the registry what each plugin holds: the grants it was given and
    /// the programs its code may start.
    pub fn set_plugin_facts(&self, facts: BTreeMap<String, PluginFacts>) {
        *self.host.plugins.lock().unwrap_or_else(|e| e.into_inner()) = facts;
    }

    /// Refuse every registration from now on.
    pub fn freeze(&self) {
        self.state().frozen = true;
    }

    fn reserved(name: &str) -> Option<&'static Reserved> {
        reserved().into_iter().find(|r| r.name == name)
    }

    /// Whether `owner` holds `kind` (for the tool `id`, when the grant takes
    /// ids). Anything but a plugin does.
    fn holds(&self, owner: &Owner, kind: GrantKind, id: Option<&str>) -> bool {
        let Owner::Plugin(name) = owner else {
            return true;
        };
        let plugins = self.host.plugins.lock().unwrap_or_else(|e| e.into_inner());
        plugins.get(name).is_some_and(|facts| {
            facts.grants.iter().any(|grant| {
                grant.grant == kind
                    && matches!(grant.state, GrantStatus::Approved | GrantStatus::Implicit)
                    && (!kind.takes_ids() || grant.id.as_deref() == id)
            })
        })
    }

    /// Add `def` to the registry, or say why not.
    fn insert(&self, who: &Registrant, def: ToolDef) -> Result<(), String> {
        let name = def.spec.name.clone();
        let mut state = self.state();
        if state.frozen {
            return Err("registry frozen: use /reload".to_string());
        }
        if def.spec.replace {
            for owner in &who.checked {
                if !self.holds(owner, GrantKind::ToolReplace, Some(&name)) {
                    return Err(format!(
                        "{} needs the tool_replace grant for {name} to replace a tool",
                        label(owner)
                    ));
                }
            }
        }
        if def.spec.default_effect == Some(ToolEffect::Allow) {
            for owner in &who.checked {
                if !self.holds(owner, GrantKind::PermissionAllow, None) {
                    return Err(format!(
                        "{} needs the permission_allow grant to declare default_effect = \
                         \"allow\"",
                        label(owner)
                    ));
                }
            }
        }
        let layer = def.origin.layer;
        let entries = state.entries.entry(name.clone()).or_default();
        if let Some(existing) = entries.iter().find(|e| e.origin.layer == layer)
            && !def.spec.replace
        {
            return Err(format!(
                "tool {name} is already registered by {}. Set replace = true to take its place",
                label(&existing.owner)
            ));
        }
        // Anything below this layer is shadowed by the new entry: a lower
        // layer's tool, and a built-in whatever else is registered.
        let held_by = match entries.iter().rev().find(|e| e.origin.layer < layer) {
            Some(lower) => Some(label(&lower.owner)),
            None if Self::reserved(&name).is_some() => Some("builtin".to_string()),
            None => None,
        };
        if let Some(held_by) = held_by
            && !def.spec.replace
        {
            return Err(format!(
                "tool {name} would shadow the one from {held_by}. Set replace = true to take its \
                 place{}",
                if matches!(who.owner, Owner::Plugin(_)) {
                    ", which needs the tool_replace grant"
                } else {
                    ""
                }
            ));
        }
        entries.retain(|e| e.origin.layer != layer);
        let at = entries
            .iter()
            .position(|e| e.origin.layer > layer)
            .unwrap_or(entries.len());
        entries.insert(at, Arc::new(def));
        state.disabled.remove(&name);
        Ok(())
    }

    fn def_for(
        &self,
        who: &Registrant,
        spec: ToolSpec,
        run: Option<String>,
        args: Option<String>,
    ) -> ToolDef {
        let origin = Origin {
            layer: layer_of(&who.owner),
            plugin: who.owner.plugin().map(str::to_string),
            source: Some(who.source.clone()),
        };
        ToolDef::new(spec, who.owner.clone(), origin, run, args)
    }

    /// Register a tool a data file declared.
    pub fn register_data(&self, who: &Registrant, spec: ToolSpec) -> Result<(), String> {
        let def = self.def_for(who, spec, None, None);
        self.insert(who, def)
    }

    fn register_lua(
        &self,
        lua: &Lua,
        who: &Registrant,
        spec: ToolSpec,
        run: Option<Function>,
        args: Option<Function>,
    ) -> Result<(), String> {
        let id = |what: &str| format!("{}:{}:{what}", who.owner.key(), spec.name);
        let run_id = run.as_ref().map(|_| id("run"));
        let args_id = args.as_ref().map(|_| id("args"));
        let def = self.def_for(who, spec, run_id.clone(), args_id.clone());
        self.insert(who, def)?;
        let mut callbacks = self
            .host
            .callbacks
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for (id, function) in [(run_id, run), (args_id, args)] {
            if let (Some(id), Some(function)) = (id, function) {
                callbacks
                    .register(lua, id, function)
                    .map_err(|e| e.to_string())?;
            }
        }
        Ok(())
    }

    /// Whether `owner` may change the tools named `name`: its own, or any
    /// when it is the user or the project.
    fn may_touch(&self, state: &State, owner: &Owner, name: &str) -> Result<(), String> {
        if !matches!(owner, Owner::Plugin(_)) {
            return Ok(());
        }
        match state.entries.get(name) {
            Some(entries) if entries.iter().all(|e| &e.owner == owner) => Ok(()),
            Some(entries) => {
                let other = entries
                    .iter()
                    .find(|e| &e.owner != owner)
                    .map(|e| label(&e.owner))
                    .unwrap_or_default();
                Err(format!(
                    "tool {name} belongs to {other}. Only the user's and the project's files \
                     change another owner's tools"
                ))
            }
            None if Self::reserved(name).is_some() => Err(format!(
                "tool {name} is built in. Only the user's and the project's files turn one off"
            )),
            None => Err(format!("no tool named {name}")),
        }
    }

    fn exists(&self, state: &State, name: &str) -> bool {
        state.entries.contains_key(name) || Self::reserved(name).is_some()
    }

    /// Take `name` out of the registry: the caller's own definitions, or all
    /// of them for the user and the project.
    fn unregister(&self, owner: &Owner, name: &str) -> Result<(), String> {
        let mut state = self.state();
        if state.frozen {
            return Err("registry frozen: use /reload".to_string());
        }
        if !self.exists(&state, name) {
            return Err(format!("no tool named {name}"));
        }
        self.may_touch(&state, owner, name)?;
        let everything = !matches!(owner, Owner::Plugin(_));
        if let Some(entries) = state.entries.get_mut(name) {
            entries.retain(|e| !everything && &e.owner != owner);
            if entries.is_empty() {
                state.entries.remove(name);
            }
        }
        // What the user removes and nothing else holds is a built-in: it is
        // turned off.
        if everything && Self::reserved(name).is_some() {
            state.disabled.insert(name.to_string());
        }
        Ok(())
    }

    /// Keep `name` out of the session's tool list.
    fn disable(&self, owner: &Owner, name: &str) -> Result<(), String> {
        let mut state = self.state();
        if state.frozen {
            return Err("registry frozen: use /reload".to_string());
        }
        if !self.exists(&state, name) {
            return Err(format!("no tool named {name}"));
        }
        self.may_touch(&state, owner, name)?;
        state.disabled.insert(name.to_string());
        Ok(())
    }

    /// `rb.opt.tools.disabled`: replace the configured list. Each later
    /// config layer replaces the one before, as lists do in `rb.opt`. Whether
    /// a tool of each name exists is checked at the freeze
    /// ([`Self::unknown_configured`]), since a plugin may still register it.
    pub fn stage_configured_disabled(&self, names: &[String]) -> Result<(), String> {
        let mut state = self.state();
        if state.frozen {
            return Err("registry frozen: use /reload".to_string());
        }
        state.configured_disabled = names.iter().cloned().collect();
        Ok(())
    }

    /// Names in `rb.opt.tools.disabled` that no tool has: a typo, or a plugin
    /// that is not enabled.
    pub fn unknown_configured(&self) -> Vec<String> {
        let state = self.state();
        state
            .configured_disabled
            .iter()
            .filter(|name| !self.exists(&state, name))
            .cloned()
            .collect()
    }

    /// What the tools add to a session's set.
    pub fn overlay(&self) -> Overlay {
        let state = self.state();
        let mut overlay = Overlay::default();
        for (name, entries) in &state.entries {
            if Self::is_off(&state, name) {
                continue;
            }
            if let Some(top) = entries.last() {
                overlay
                    .add
                    .push((name.clone(), tool_runner::build(top, &self.host)));
            }
        }
        overlay.remove = state
            .disabled
            .union(&state.configured_disabled)
            .cloned()
            .collect();
        overlay
    }

    fn is_off(state: &State, name: &str) -> bool {
        state.disabled.contains(name) || state.configured_disabled.contains(name)
    }

    /// `ToolInfo` (`lua-api.md` 21.4) of `name`, or `None` when no tool of
    /// that name is in force.
    fn info(&self, state: &State, name: &str) -> Option<serde_json::Value> {
        if Self::is_off(state, name) {
            return None;
        }
        let entries = state
            .entries
            .get(name)
            .filter(|entries| !entries.is_empty());
        let reserved = Self::reserved(name);
        let Some(top) = entries.and_then(|entries| entries.last()) else {
            let reserved = reserved?;
            let (description, schema, category, concurrency) = match &reserved.descriptor {
                Some(d) => (
                    d.description.clone(),
                    d.input_schema.clone(),
                    category_word(d.category),
                    concurrency_word(d.concurrency),
                ),
                None => (
                    String::new(),
                    json!({"type": "object"}),
                    "execute",
                    "exclusive",
                ),
            };
            return Some(json!({
                "name": name,
                "description": description,
                "input_schema": schema,
                "category": category,
                "concurrency": concurrency,
                "default_effect": null,
                "owner": "builtin",
                "layer": "builtin",
                "shadows": [],
                "unavailable": false,
            }));
        };
        let entries = entries.expect("a top entry came from them");
        let mut shadows: Vec<String> = entries[..entries.len() - 1]
            .iter()
            .map(|e| label(&e.owner))
            .collect();
        if reserved.is_some() {
            shadows.insert(0, "builtin".to_string());
        }
        let spec = &top.spec;
        Some(json!({
            "name": name,
            "description": spec.description,
            "input_schema": spec.input_schema,
            "category": category_word(spec.category),
            "concurrency": concurrency_word(spec.concurrency),
            "default_effect": spec.default_effect.map(|e| match e {
                ToolEffect::Allow => "allow",
                ToolEffect::Ask => "ask",
            }),
            "owner": label(&top.owner),
            "layer": layer_word(top.origin.layer),
            "shadows": shadows,
            "unavailable": top.unavailable(),
        }))
    }

    fn get(&self, name: &str) -> Option<serde_json::Value> {
        let state = self.state();
        self.info(&state, name)
    }

    fn list(&self) -> Vec<serde_json::Value> {
        let state = self.state();
        let mut names: BTreeSet<&str> = state.entries.keys().map(String::as_str).collect();
        names.extend(reserved().iter().map(|r| r.name.as_str()));
        names
            .into_iter()
            .filter_map(|name| self.info(&state, name))
            .collect()
    }
}

/// Take the functions out of a Lua spec: what is left is data.
struct Split {
    json: serde_json::Value,
    fns: LuaFns,
    run: Option<Function>,
    args: Option<Function>,
}

fn split(spec: &Table) -> Result<Split, String> {
    let mut map = serde_json::Map::new();
    let mut run = None;
    let mut args = None;
    for pair in spec.pairs::<Value, Value>() {
        let (key, value) = pair.map_err(|e| e.to_string())?;
        let Value::String(key) = key else {
            return Err("the spec has a key that is not a name".to_string());
        };
        let key = key.to_str().map_err(|e| e.to_string())?.to_string();
        match (key.as_str(), value) {
            ("run", Value::Function(function)) => run = Some(function),
            ("run", _) => return Err("run: must be a function".to_string()),
            ("command", Value::Table(command)) => {
                let mut inner = serde_json::Map::new();
                for pair in command.pairs::<Value, Value>() {
                    let (key, value) = pair.map_err(|e| e.to_string())?;
                    let Value::String(key) = key else {
                        return Err("command has a key that is not a name".to_string());
                    };
                    let key = key.to_str().map_err(|e| e.to_string())?.to_string();
                    match (key.as_str(), value) {
                        ("args", Value::Function(function)) => args = Some(function),
                        (_, value) => {
                            let json = rb_lua::json::from_lua(&value)
                                .map_err(|e| format!("command.{key}: {e}"))?;
                            inner.insert(key, json);
                        }
                    }
                }
                map.insert(key, serde_json::Value::Object(inner));
            }
            (_, value) => {
                let json = rb_lua::json::from_lua(&value).map_err(|e| format!("{key}: {e}"))?;
                map.insert(key, json);
            }
        }
    }
    let fns = LuaFns {
        run: run.is_some(),
        args: args.is_some(),
    };
    Ok(Split {
        json: serde_json::Value::Object(map),
        fns,
        run,
        args,
    })
}

pub fn install(lua: &Lua, api: Arc<ToolsApi>) -> mlua::Result<()> {
    let namespace = super::super::namespace(lua, "tools")?;
    register(lua, &namespace, &api)?;
    inspect(lua, &namespace, &api)?;
    remove(lua, &namespace, &api)?;
    Ok(())
}

fn register(lua: &Lua, namespace: &Table, api: &Arc<ToolsApi>) -> mlua::Result<()> {
    const WHAT: &str = "rb.tools.register";
    let api = api.clone();
    namespace.set(
        "register",
        lua.create_function(move |lua, spec: Table| {
            let attribution = attribution::check_registration(lua, WHAT)?;
            let who = Registrant::of(&attribution, attribution::current_root(lua).label);
            let split = split(&spec).map_err(|e| fail(WHAT, e))?;
            let parsed = ToolSpec::parse(&split.json, split.fns).map_err(|e| fail(WHAT, e))?;
            api.register_lua(lua, &who, parsed, split.run, split.args)
                .map_err(|e| fail(WHAT, e))
        })?,
    )?;
    rb_lua::doc::register(
        lua,
        FnDoc::sig(
            "rb.tools.register",
            "fun(spec: ToolSpec)",
            "Register a tool the model can call: `run` is a Lua function, `command` a program started \
             with no shell. The input is checked against `input_schema`, a subset of JSON Schema, \
             before the permission layer sees the call. A tool that raises three times in a row \
             answers with a fixed error for the rest of the session. A name a built-in or another \
             layer holds needs `replace = true`, and a plugin needs the `tool_replace` grant for it.",
        )
        .phase(Phase::Reg)
        .vms(&[VmKind::Session]),
    )
}

fn inspect(lua: &Lua, namespace: &Table, api: &Arc<ToolsApi>) -> mlua::Result<()> {
    let get_api = api.clone();
    namespace.set(
        "get",
        lua.create_function(move |lua, name: String| match get_api.get(&name) {
            Some(info) => rb_lua::json::to_lua(lua, &info),
            None => Ok(Value::Nil),
        })?,
    )?;
    rb_lua::doc::register(
        lua,
        FnDoc::sig(
            "rb.tools.get",
            "fun(name: string): ToolInfo?",
            "The tool in force under `name`, or nil. Built-in tools are there too.",
        )
        .vms(&[VmKind::Session]),
    )?;
    let list_api = api.clone();
    namespace.set(
        "list",
        lua.create_function(move |lua, ()| {
            rb_lua::json::to_lua(lua, &serde_json::Value::Array(list_api.list()))
        })?,
    )?;
    rb_lua::doc::register(
        lua,
        FnDoc::sig(
            "rb.tools.list",
            "fun(): ToolInfo[]",
            "Every tool in force, sorted by name.",
        )
        .vms(&[VmKind::Session]),
    )
}

fn remove(lua: &Lua, namespace: &Table, api: &Arc<ToolsApi>) -> mlua::Result<()> {
    const UNREGISTER: &str = "rb.tools.unregister";
    let unregister_api = api.clone();
    namespace.set(
        "unregister",
        lua.create_function(move |lua, name: String| {
            let attribution = attribution::check_registration(lua, UNREGISTER)?;
            let who = Registrant::of(&attribution, String::new());
            unregister_api
                .unregister(&who.owner, &name)
                .map_err(|e| fail(UNREGISTER, e))
        })?,
    )?;
    rb_lua::doc::register(
        lua,
        FnDoc::sig(
            "rb.tools.unregister",
            "fun(name: string)",
            "Remove a tool you registered. The user's and the project's files may remove any, a \
             built-in included, which turns it off.",
        )
        .phase(Phase::Reg)
        .vms(&[VmKind::Session]),
    )?;
    const DISABLE: &str = "rb.tools.disable";
    let disable_api = api.clone();
    namespace.set(
        "disable",
        lua.create_function(move |lua, name: String| {
            let attribution = attribution::check_registration(lua, DISABLE)?;
            let who = Registrant::of(&attribution, String::new());
            disable_api
                .disable(&who.owner, &name)
                .map_err(|e| fail(DISABLE, e))
        })?,
    )?;
    rb_lua::doc::register(
        lua,
        FnDoc::sig(
            "rb.tools.disable",
            "fun(name: string)",
            "Keep a tool out of the session's tool list. Same ownership rule as `unregister`.",
        )
        .phase(Phase::Reg)
        .vms(&[VmKind::Session]),
    )
}
