//! `rb.prompt` (`lua-api.md` 5, plugins 16): the sections of the session's
//! system prompt.
//!
//! Adding is open to every plugin, for the ids its manifest declares under
//! `prompt.sections`, and to the user's and the project's files under
//! `user.` and `project.`. Replacing and removing are privileged: the user's
//! and the project's files may, a plugin only with an approved
//! `prompt_replace` grant naming the section, and then only with the text of
//! a `prompts/*.md` file whose hash the grant recorded. No grant covers a
//! protected section. A plugin's `prompts/*.md` files register the same
//! things from data (`register_files`), before its scripts run.
//!
//! The runtime's `prompt` component, and only it, defines the core sections
//! (`rb.prompt.core`): the base prompt, the subagent contract, what notes
//! are, the instruction files, the environment block and the compaction
//! prompt. They are ordinary sections at the runtime's rank: the user's and
//! the project's files replace or remove them as any other.
//!
//! The registry freezes at the end of the load into the
//! `rb_agent::prompt::PromptPlan` the session assembles from. A section's
//! `build` function runs at assembly, on the VM's actor.

use super::fail;
use crate::plugins::prompt_files::{file_hash, is_prompt_file, split_front_matter};
use crate::script::actor::ActorLink;
use futures_util::future::BoxFuture;
use mlua::{Function, Lua, Table, Value};
use rb_agent::prompt::sections::{
    self, ActKind, AddedSection, BuildCtx, CoreFacts, CoreSection, EnvOptions, InstructionCaps,
    Offer, PromptPlan, SectionAct, SectionBody, SectionBuilder,
};
use rb_lua::actor::{CallError, Callback};
use rb_lua::attribution::{self, Attribution, Owner, Root};
use rb_lua::doc::{FnDoc, Phase, VmKind};
use rb_lua::{CallbackTable, PluginRoot};
use rb_schema::plugin::GrantKind;
use rb_schema::prompt::{AgentPatchInfo, AgentScope, Band};
use rb_schema::registry::{Layer, Origin};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// What each builder made, by section and context.
type BuildMemo = Arc<Mutex<HashMap<(String, BuildCtx), Option<String>>>>;

/// Most results the memo keeps. A key holds the facts of a core section,
/// which change with the date, the branch and the instruction files, so a
/// long-lived registry would otherwise keep every version it ever made.
const MEMO_ENTRIES: usize = 256;

/// The runtime component that defines the core sections.
pub const PROMPT_COMPONENT: &str = "prompt";

/// An agent's prompt function: the callback that holds it, and its builder.
type AgentPromptFn = (String, Arc<dyn SectionBuilder>);

/// A message of the freeze: a selection that did not apply, or the fallback
/// to the built-in prompt, which is an error.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FreezeNote {
    pub error: bool,
    pub message: String,
}

impl FreezeNote {
    fn warning(message: String) -> Self {
        Self {
            error: false,
            message,
        }
    }

    fn error(message: String) -> Self {
        Self {
            error: true,
            message,
        }
    }
}

/// What the registry knows of one enabled plugin.
#[derive(Clone)]
pub struct PluginPrompt {
    /// `prompt.sections` of its manifest.
    pub sections: Vec<String>,
    /// `prompt.max_section_bytes`.
    pub max_section_bytes: usize,
    pub root: PluginRoot,
    /// Its place in the load order.
    pub rank: usize,
    /// The sections an approved `prompt_replace` grant lets it replace or
    /// remove, each with the hashes of the replacement files the approval
    /// covered (`ResolvedPlugin::replace_files`).
    pub replace: BTreeMap<String, BTreeSet<String>>,
    /// Whether it is the runtime's own copy, not a plugin that replaces a
    /// runtime component.
    pub runtime: bool,
}

/// A plugin's `prompts/*.md` file as read.
struct PromptFile {
    keys: BTreeMap<String, String>,
    text: String,
    /// The SHA-256 of the file as it is on disk, the hash a grant records.
    sha256: String,
}

#[derive(Default)]
struct State {
    added: Vec<AddedSection>,
    /// `rb.prompt.core`: the core sections, in the order defined.
    core: Vec<CoreSection>,
    acts: Vec<SectionAct>,
    offers: Vec<Offer>,
    /// `rb.prompt.use`: the section, the variant, who selected it.
    selections: Vec<(String, String, Origin)>,
    frozen: bool,
    /// The names `rb.prompt.instruction_files` answers with, set at freeze.
    instruction_files: Option<Vec<String>>,
    config_patches: Vec<rb_schema::config::ConfigPatch>,
}

/// The prompt registry of one VM.
pub struct PromptApi {
    state: Mutex<State>,
    plugins: Mutex<BTreeMap<String, PluginPrompt>>,
    callbacks: Arc<Mutex<CallbackTable>>,
    actor: ActorLink,
    budget_ms: Arc<AtomicU64>,
    /// What each builder made, by section and context, for this freeze:
    /// parallel children of one agent do not each run every builder.
    memo: BuildMemo,
    /// The agents' prompt functions (`AgentPrompt::LuaFunction`), by key:
    /// the callback that holds each and its builder.
    agent_prompts: Mutex<BTreeMap<String, AgentPromptFn>>,
    agent_seq: AtomicU64,
}

/// A registration's owner as the report names it.
fn origin_of(owner: &Owner, source: Option<String>) -> Origin {
    let (layer, plugin) = match owner {
        Owner::Plugin(name) => (Layer::Plugin, Some(name.clone())),
        Owner::Project => (Layer::Project, None),
        Owner::User | Owner::Host => (Layer::User, None),
    };
    Origin {
        layer,
        plugin,
        source,
    }
}

/// The owner of a registration; the host's own Lua acts as the user.
fn owner_of(attribution: &Attribution) -> Owner {
    match &attribution.owner {
        Owner::Host => Owner::User,
        other => other.clone(),
    }
}

/// The prefix the owner's section ids carry.
fn prefix_of(owner: &Owner) -> String {
    match owner {
        Owner::Plugin(name) => name.clone(),
        Owner::Project => "project".to_string(),
        Owner::User | Owner::Host => "user".to_string(),
    }
}

/// `*`, `top`, `children`, a name, or `[a, b]` from front matter.
fn scope_of_word(word: &str) -> Result<AgentScope, String> {
    let word = word.trim();
    if let Some(list) = word.strip_prefix('[').and_then(|w| w.strip_suffix(']')) {
        let names: Vec<serde_json::Value> = list
            .split(',')
            .map(|name| name.trim().trim_matches(['"', '\'']))
            .filter(|name| !name.is_empty())
            .map(|name| json!(name))
            .collect();
        return AgentScope::parse(&serde_json::Value::Array(names));
    }
    match word {
        "*" | "top" | "children" => AgentScope::parse(&json!(word)),
        name => AgentScope::parse(&json!([name])),
    }
}

impl PromptApi {
    pub fn new(actor: ActorLink, budget_ms: Arc<AtomicU64>) -> Self {
        Self {
            state: Mutex::new(State::default()),
            plugins: Mutex::new(BTreeMap::new()),
            callbacks: Arc::new(Mutex::new(CallbackTable::new())),
            actor,
            budget_ms,
            memo: Arc::new(Mutex::new(HashMap::new())),
            agent_prompts: Mutex::new(BTreeMap::new()),
            agent_seq: AtomicU64::new(0),
        }
    }

    /// The registry of the VM `lua`.
    pub fn of(lua: &Lua) -> Option<Arc<PromptApi>> {
        lua.app_data_ref::<Arc<PromptApi>>().map(|api| api.clone())
    }

    /// Keep agent `agent`'s prompt function, which assembly runs for the
    /// agent's `core.agent` text, as its owner. Returns the key the
    /// definition names. The function an agent already holds keeps its key,
    /// so a patch that hands a copy of the definition back changes nothing.
    pub fn agent_prompt(&self, lua: &Lua, agent: &str, function: Function) -> mlua::Result<String> {
        let prefix = format!("agent.{agent}.prompt.");
        let held: Vec<(String, String)> = self
            .agent_prompts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|(key, _)| key.starts_with(&prefix))
            .map(|(key, (callback, _))| (key.clone(), callback.clone()))
            .collect();
        for (key, callback) in held {
            let known = self
                .callbacks
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .function(lua, &callback)?;
            if known.as_ref() == Some(&function) {
                return Ok(key);
            }
        }
        let key = format!("{prefix}{}", self.agent_seq.fetch_add(1, Ordering::Relaxed));
        let owner = owner_of(&attribution::effective(lua));
        let callback = format!("prompt.{}.{key}", owner.key());
        let builder = self.builder(lua, &owner, &key, function)?;
        self.agent_prompts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key.clone(), (callback, builder));
        Ok(key)
    }

    /// The prompt function an agent definition names by `key`.
    pub fn agent_prompt_function(&self, lua: &Lua, key: &str) -> Option<Function> {
        let callback = self
            .agent_prompts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(key)?
            .0
            .clone();
        self.callbacks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .function(lua, &callback)
            .ok()
            .flatten()
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn plugin(&self, name: &str) -> Option<PluginPrompt> {
        self.plugins
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(name)
            .cloned()
    }

    /// Tell the registry what each enabled plugin declared and holds.
    pub fn set_plugins(&self, plugins: BTreeMap<String, PluginPrompt>) {
        *self.plugins.lock().unwrap_or_else(|e| e.into_inner()) = plugins;
    }

    fn open(&self) -> Result<std::sync::MutexGuard<'_, State>, String> {
        let state = self.state();
        if state.frozen {
            return Err("registry frozen: use /reload".to_string());
        }
        Ok(state)
    }

    /// Whether `owner` may name section `id` as its own.
    fn check_own_id(&self, owner: &Owner, id: &str, what: &str) -> Result<(), String> {
        let prefix = prefix_of(owner);
        let name = id
            .strip_prefix(&prefix)
            .and_then(|rest| rest.strip_prefix('.'))
            .filter(|name| crate::plugins::valid_name_part(name));
        if name.is_none() {
            return Err(format!(
                "{what} {id:?} is not \"{prefix}.<name>\" with a name of [a-z0-9_.-]{{1,64}}"
            ));
        }
        if let Owner::Plugin(plugin) = owner {
            let declared = self
                .plugin(plugin)
                .is_some_and(|facts| facts.sections.iter().any(|s| s == id));
            if !declared {
                return Err(format!(
                    "{id} is not declared under prompt.sections in {plugin}'s plugin.json"
                ));
            }
        }
        Ok(())
    }

    /// A plugin's `prompts/*.md` file: its front matter and its text.
    fn read_file(&self, plugin: &str, rel: &str) -> Result<PromptFile, String> {
        if !is_prompt_file(rel) {
            return Err(format!(
                "file {rel:?} is not a prompts/*.md path: a file directly in prompts/"
            ));
        }
        let facts = self
            .plugin(plugin)
            .ok_or_else(|| format!("{plugin} is not an enabled plugin"))?;
        let raw = facts
            .root
            .read(rel)
            .ok_or_else(|| format!("{plugin} has no file {rel}"))?;
        let (keys, text) = split_front_matter(&raw);
        Ok(PromptFile {
            keys,
            text,
            sha256: file_hash(&raw),
        })
    }

    /// Check that plugin `plugin`'s replacement of `id` is a file its grant
    /// approved: resolution recorded the hash of every file the approval
    /// covered, and a file changed or added since is not among them.
    fn check_file(&self, plugin: &str, id: &str, rel: &str, sha256: &str) -> Result<(), String> {
        let approved = self
            .plugin(plugin)
            .and_then(|facts| facts.replace.get(id).cloned())
            .is_some_and(|hashes| hashes.contains(sha256));
        if approved {
            Ok(())
        } else {
            Err(format!(
                "{rel} is not a text the prompt_replace grant for {id} approved: the file changed \
                 since, or the grant covers other files"
            ))
        }
    }

    /// The cap of a plugin's section.
    fn cap_of(&self, owner: &Owner) -> Option<usize> {
        owner.plugin().map(|plugin| {
            self.plugin(plugin)
                .map_or(sections::DEFAULT_SECTION_BYTES, |p| p.max_section_bytes)
        })
    }

    fn rank_of(&self, owner: &Owner) -> usize {
        owner
            .plugin()
            .and_then(|plugin| self.plugin(plugin))
            .map_or(0, |p| p.rank)
    }

    /// Add a section, or say why not.
    fn add(&self, owner: &Owner, mut section: AddedSection) -> Result<(), String> {
        self.check_own_id(owner, &section.id, "section")?;
        if let (Some(cap), SectionBody::Text(text)) = (section.max_bytes, &section.body)
            && text.len() > cap
        {
            return Err(format!(
                "{} is {} bytes, over its cap of {cap} bytes",
                section.id,
                text.len()
            ));
        }
        section.rank = self.rank_of(owner);
        let mut state = self.open()?;
        // Re-adding one's own id replaces one's own section (plugins 16.3
        // rule 6): ids carry the owner's prefix, so no other owner has it.
        state.added.retain(|s| s.id != section.id);
        state.added.push(section);
        Ok(())
    }

    /// Check that `owner` may replace or remove `id` for `agents`, as
    /// `checked` all must pass.
    fn check_act(
        &self,
        lua: Option<&Lua>,
        attribution: &Attribution,
        id: &str,
        agents: &AgentScope,
    ) -> Result<(), String> {
        if id == "core.agent" {
            return Err(
                "core.agent is the agent's own prompt: change it with rb.agents.patch".to_string(),
            );
        }
        if sections::top_level_only(id) && !matches!(agents, AgentScope::All | AgentScope::Top) {
            return Err(format!(
                "{id} exists only in the top-level prompt, so a change scoped to child agents names \
                 no session. Patch the agent, or add a section scoped to it"
            ));
        }
        if sections::child_only(id) && matches!(agents, AgentScope::Top) {
            return Err(format!("{id} exists only in a child agent's prompt"));
        }
        for owner in attribution.checked() {
            let Owner::Plugin(plugin) = owner else {
                continue;
            };
            if sections::is_protected(id) {
                return Err(format!(
                    "{id} is protected: no plugin replaces or removes it. The user's files can"
                ));
            }
            let held = match lua {
                Some(lua) => {
                    super::authority::plugin_holds(lua, plugin, GrantKind::PromptReplace, Some(id))
                }
                None => self
                    .plugin(plugin)
                    .is_some_and(|p| p.replace.contains_key(id)),
            };
            if !held {
                return Err(format!(
                    "plugin {plugin} needs an approved prompt_replace grant naming {id}"
                ));
            }
        }
        Ok(())
    }

    /// [`check_act`](Self::check_act) for a removal: the compaction prompt is
    /// replaced, never removed, since a summary needs one.
    fn check_remove(
        &self,
        lua: Option<&Lua>,
        attribution: &Attribution,
        id: &str,
        agents: &AgentScope,
    ) -> Result<(), String> {
        if id == sections::COMPACT_ID {
            return Err(format!(
                "{id} is the prompt of the summary request: replace it, a summary needs one"
            ));
        }
        self.check_act(lua, attribution, id, agents)
    }

    /// Whether the call may define core section `id`: the component's own
    /// code, under its own root. Every owner the call is checked as, and the
    /// root it runs under, is the `prompt` plugin, so another plugin or the
    /// user's file that calls the component's module defines nothing.
    fn check_core(&self, attribution: &Attribution, root: &Owner, id: &str) -> Result<(), String> {
        let component = Owner::Plugin(PROMPT_COMPONENT.to_string());
        if attribution.checked().any(|owner| *owner != component) || *root != component {
            return Err(format!(
                "only the runtime's {PROMPT_COMPONENT} component defines core sections: \
                 replace {id} with rb.prompt.replace"
            ));
        }
        if !sections::is_definable_core(id) {
            return Err(format!(
                "{id} is not a core section the {PROMPT_COMPONENT} component defines"
            ));
        }
        Ok(())
    }

    /// Whether the `prompt` plugin is the runtime's own copy. A registry
    /// that was told of no plugin (a test) counts it so.
    fn component_is_runtime(&self) -> bool {
        self.plugin(PROMPT_COMPONENT)
            .is_none_or(|facts| facts.runtime)
    }

    /// Define the core section `id`: the `prompt` component's own text.
    fn define_core(&self, id: &str, section: CoreSection) -> Result<(), String> {
        let mut state = self.open()?;
        // A second definition takes the first one's place in the order.
        match state.core.iter().position(|s| s.id == id) {
            Some(at) => state.core[at] = section,
            None => state.core.push(section),
        }
        Ok(())
    }

    /// Who a core section belongs to: the runtime's component reads as the
    /// built-in text it is, so a session's notice of changes and its report
    /// say nothing new. A plugin that replaces the component is named.
    fn core_origin(&self, source: String) -> Origin {
        let runtime = self.component_is_runtime();
        Origin {
            layer: Layer::Builtin,
            plugin: (!runtime).then(|| PROMPT_COMPONENT.to_string()),
            source: Some(source),
        }
    }

    fn push_act(&self, act: SectionAct) -> Result<(), String> {
        let mut state = self.open()?;
        // One owner's last word on a section is its word (rule 5).
        state
            .acts
            .retain(|a| !(a.section == act.section && a.owner.same_owner(&act.owner)));
        state.acts.push(act);
        Ok(())
    }

    /// Register what a plugin's `prompts/*.md` files declare: sections with
    /// `id`, variants with `offers`, replacements with `replaces`. Returns
    /// a message per file that did not register.
    pub fn register_files(&self, plugin: &str, files: &[String]) -> Vec<(String, String)> {
        let owner = Owner::Plugin(plugin.to_string());
        let attribution = Attribution {
            owner: owner.clone(),
            also: None,
        };
        let mut problems = Vec::new();
        for rel in files {
            let result = self.read_file(plugin, rel).and_then(|file| {
                let PromptFile { keys, text, sha256 } = file;
                let origin = origin_of(&owner, Some(format!("{plugin}/{rel}")));
                let agents = match keys.get("agents") {
                    Some(word) => scope_of_word(word)?,
                    None => AgentScope::All,
                };
                if let Some(section) = keys.get("replaces") {
                    // Applies only under the grant whose hash matches the
                    // file, which resolution checked.
                    self.check_act(None, &attribution, section, &agents)
                        .and_then(|()| self.check_file(plugin, section, rel, &sha256))
                        .map_err(|e| format!("replacement of {section} not applied: {e}"))?;
                    return self.push_act(SectionAct {
                        section: section.clone(),
                        owner: origin,
                        agents,
                        kind: ActKind::Replace(SectionBody::Text(text)),
                    });
                }
                if let Some(section) = keys.get("offers") {
                    let id = keys
                        .get("id")
                        .ok_or_else(|| "an offer names its variant with id".to_string())?;
                    return self.offer(
                        &owner,
                        section,
                        id,
                        keys.get("label").cloned(),
                        text,
                        origin,
                    );
                }
                let Some(id) = keys.get("id") else {
                    // A file that only a script names, as a builder's
                    // template or a replacement it passes by path.
                    return Ok(());
                };
                let band = match keys.get("band") {
                    Some(word) => Band::from_word(word)
                        .ok_or_else(|| format!("band {word:?} is not role, context or env"))?,
                    None => Band::Context,
                };
                let order = match keys.get("order") {
                    Some(word) => parse_order(word.parse::<i64>().ok())?,
                    None => 50,
                };
                self.add(
                    &owner,
                    AddedSection {
                        id: id.clone(),
                        band,
                        order,
                        agents,
                        owner: origin,
                        body: SectionBody::Text(text),
                        max_bytes: self.cap_of(&owner),
                        rank: 0,
                    },
                )
            });
            if let Err(message) = result {
                problems.push((rel.clone(), message));
            }
        }
        problems
    }

    fn offer(
        &self,
        owner: &Owner,
        section: &str,
        id: &str,
        label: Option<String>,
        text: String,
        origin: Origin,
    ) -> Result<(), String> {
        if !owner.is_plugin() {
            return Err("only a plugin offers a variant".to_string());
        }
        self.check_own_id(owner, id, "variant")?;
        if let Some(cap) = self.cap_of(owner)
            && text.len() > cap
        {
            return Err(format!(
                "{id} is {} bytes, over its cap of {cap} bytes",
                text.len()
            ));
        }
        let mut state = self.open()?;
        state.offers.retain(|o| o.id != id);
        state.offers.push(Offer {
            section: section.to_string(),
            id: id.to_string(),
            label,
            owner: origin,
            text,
        });
        Ok(())
    }

    /// Modular config is collected only from trusted user/project roots. Check
    /// acts here, before storing anything, using the runtime API's gate.
    /// Stage the `prompt` patches. An id in `remove` or `use` that cannot
    /// apply is dropped from its patch and reported; the rest of the patch
    /// (the other ids, `max_total_bytes`) is kept. A patch from a plugin is
    /// refused whole.
    pub fn stage_config(
        &self,
        patches: &[rb_schema::config::ConfigPatch],
    ) -> Result<Vec<String>, String> {
        use rb_schema::config::ConfigAuthority;
        let mut problems = Vec::new();
        let mut kept = Vec::new();
        for patch in patches.iter().filter(|p| p.path == "prompt") {
            let owner = match patch.origin.authority {
                ConfigAuthority::User => Owner::User,
                ConfigAuthority::Project => Owner::Project,
                _ => {
                    return Err(
                        "prompt configuration requires user or trusted project authority".into(),
                    );
                }
            };
            let attribution = Attribution { owner, also: None };
            let mut patch = patch.clone();
            if let Some(remove) = patch
                .value
                .get_mut("remove")
                .and_then(serde_json::Value::as_array_mut)
            {
                remove.retain(|id| {
                    let Some(id) = id.as_str() else { return true };
                    match self.check_remove(None, &attribution, id, &AgentScope::All) {
                        Ok(()) => true,
                        Err(why) => {
                            problems.push(format!("prompt.remove: {why}. The id is dropped"));
                            false
                        }
                    }
                });
            }
            if let Some(selections) = patch
                .value
                .get_mut("use")
                .and_then(serde_json::Value::as_object_mut)
            {
                selections.retain(|id, _| {
                    match self.check_act(None, &attribution, id, &AgentScope::All) {
                        Ok(()) => true,
                        Err(why) => {
                            problems.push(format!("prompt.use: {why}. The entry is dropped"));
                            false
                        }
                    }
                });
            }
            kept.push(patch);
        }
        self.open()?.config_patches.extend(kept);
        Ok(problems)
    }

    /// Freeze the registry: nothing registers after this. The plan applies
    /// the `rb.opt.prompt` patches of the files, the user's then the
    /// project's, and the selections that name a variant on offer. What did
    /// not apply comes back as messages.
    pub fn freeze(&self, agent_patches: Vec<AgentPatchInfo>) -> (PromptPlan, Vec<FreezeNote>) {
        let mut state = self.state();
        state.frozen = true;
        let mut problems = Vec::new();
        let mut acts = state.acts.clone();
        let mut max_total_bytes = None;
        let mut instruction_caps = InstructionCaps::default();
        let mut env = EnvOptions::default();
        let mut instruction_files = None;
        let mut global_instruction_file = None;
        let mut selections = state.selections.clone();
        // Removal lists replace across authorities; emit only after replay so
        // a project list can clear user declarations, but not runtime acts.
        let mut removes = Vec::new();
        for layer in [Layer::User, Layer::Project] {
            let mut uses = BTreeMap::new();
            for patch in state
                .config_patches
                .iter()
                .filter(|p| match p.origin.authority {
                    rb_schema::config::ConfigAuthority::User => layer == Layer::User,
                    rb_schema::config::ConfigAuthority::Project => layer == Layer::Project,
                    _ => false,
                })
            {
                let origin = Origin {
                    layer,
                    plugin: None,
                    source: Some(patch.origin.source.clone()),
                };
                if let Some(value) = patch.value.get("max_total_bytes") {
                    max_total_bytes =
                        serde_json::from_value(value.clone()).expect("validated prompt cap");
                }
                // A patch holds the keys a file set: each one applies over
                // what the earlier files left. The collector checked them.
                let caps = patch.value.get("instructions");
                let count = |key: &str| {
                    caps.and_then(|c| c.get(key))
                        .and_then(serde_json::Value::as_u64)
                        .map(|n| n as usize)
                };
                if let Some(n) = count("max_file_bytes") {
                    instruction_caps.max_file_bytes = n;
                }
                if let Some(n) = count("max_total_bytes") {
                    instruction_caps.max_total_bytes = n;
                }
                let facts = patch.value.get("env");
                let flag = |key: &str| {
                    facts
                        .and_then(|f| f.get(key))
                        .and_then(serde_json::Value::as_bool)
                };
                if let Some(on) = flag("git") {
                    env.git = on;
                }
                if let Some(on) = flag("date") {
                    env.date = on;
                }
                if let Some(on) = flag("platform") {
                    env.platform = on;
                }
                // Which files go into the prompt is the user's word alone, even
                // if a project patch got past the collector.
                if layer == Layer::Project {
                    // skip both file-name options
                } else if let Some(value) = patch.value.get("instruction_files") {
                    instruction_files = Some(
                        serde_json::from_value(value.clone())
                            .expect("validated instruction file names"),
                    );
                }
                if layer != Layer::Project
                    && let Some(value) = patch.value.get("global_instruction_file")
                {
                    global_instruction_file = Some(
                        serde_json::from_value(value.clone())
                            .expect("validated global instruction file name"),
                    );
                }
                if let Some(value) = patch.value.get("remove") {
                    let ids: Vec<String> =
                        serde_json::from_value(value.clone()).expect("validated prompt removals");
                    removes = ids.into_iter().map(|id| (id, origin.clone())).collect();
                }
                if let Some(value) = patch.value.get("use") {
                    let entries: BTreeMap<String, String> =
                        serde_json::from_value(value.clone()).expect("validated prompt selections");
                    uses.extend(
                        entries
                            .into_iter()
                            .map(|(id, variant)| (id, (variant, origin.clone()))),
                    );
                }
            }
            selections.extend(
                uses.into_iter()
                    .map(|(id, (variant, origin))| (id, variant, origin)),
            );
        }
        for (id, origin) in removes {
            acts.push(SectionAct {
                section: id,
                owner: origin,
                agents: AgentScope::All,
                kind: ActKind::Remove,
            });
        }
        for (section, variant, by) in selections {
            match state
                .offers
                .iter()
                .find(|o| o.id == variant && o.section == section)
            {
                Some(offer) => acts.push(SectionAct {
                    section,
                    owner: by,
                    agents: AgentScope::All,
                    kind: ActKind::Select {
                        variant,
                        text: offer.text.clone(),
                        from: offer.owner.clone(),
                    },
                }),
                None => problems.push(FreezeNote::warning(format!(
                    "prompt variant {variant} is not on offer for {section}: no enabled plugin \
                     offers it"
                ))),
            }
        }
        let component_replaced = !self.component_is_runtime();
        if !state.core.iter().any(|s| s.id.starts_with("core.base.")) {
            problems.push(FreezeNote::error(format!(
                "the runtime's {PROMPT_COMPONENT} component defined no core.base section: it is \
                 off (rb.opt.prompt.enabled) or failed to load. The system prompt is the \
                 built-in copy"
            )));
        } else if !component_replaced {
            // The runtime's copy defines every core section: one it left
            // out means it failed partway, and the built-in copy fills in.
            let missing: Vec<&str> = sections::CORE_IDS
                .into_iter()
                .filter(|id| sections::is_definable_core(id))
                .filter(|id| !state.core.iter().any(|s| s.id == *id))
                .collect();
            if !missing.is_empty() {
                problems.push(FreezeNote::error(format!(
                    "the runtime's {PROMPT_COMPONENT} component did not define {}: it failed \
                     partway. The built-in copy stands in for them",
                    missing.join(", ")
                )));
            }
        }
        let plugins = self.plugins.lock().unwrap_or_else(|e| e.into_inner());
        let mut speaking: Vec<(usize, String)> = plugins
            .iter()
            .filter(|(name, facts)| {
                // The runtime's component is the built-in text, no plugin
                // that speaks.
                let builtin = facts.runtime && name.as_str() == PROMPT_COMPONENT;
                let speaks = !facts.sections.is_empty()
                    || !facts.replace.is_empty()
                    || state
                        .added
                        .iter()
                        .any(|s| s.owner.plugin.as_ref() == Some(name));
                speaks && !builtin
            })
            .map(|(name, facts)| (facts.rank, name.clone()))
            .collect();
        speaking.sort();
        let plan = PromptPlan {
            added: state.added.clone(),
            acts,
            offers: state.offers.clone(),
            conflicts: Vec::new(),
            agent_patches,
            max_total_bytes,
            instruction_files,
            global_instruction_file,
            instruction_caps,
            env,
            core: state.core.clone(),
            component_replaced,
            plugins: speaking.into_iter().map(|(_, name)| name).collect(),
            agent_prompts: self
                .agent_prompts
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .map(|(key, (_, builder))| (key.clone(), SectionBody::Build(builder.clone())))
                .collect(),
        };
        state.instruction_files = plan.instruction_files.clone();
        self.memo.lock().unwrap_or_else(|e| e.into_inner()).clear();
        (plan, problems)
    }

    /// `rb.prompt.instruction_files`: the file names the walk tries in each
    /// directory, as `rb.opt.prompt.instruction_files` and the default set them.
    fn instruction_files(&self) -> Vec<String> {
        self.state().instruction_files.clone().unwrap_or_else(|| {
            rb_schema::prompt::DEFAULT_INSTRUCTION_FILES
                .map(String::from)
                .into()
        })
    }

    /// `rb.prompt.list`: the registrations, before assembly.
    fn list(&self) -> serde_json::Value {
        let state = self.state();
        let mut rows = Vec::new();
        let replaced_by = |id: &str| {
            state
                .acts
                .iter()
                .rev()
                .find(|a| a.section == id && !matches!(a.kind, ActKind::Remove))
                .map(|a| rb_schema::prompt::owner_word(&a.owner))
        };
        let offered = |id: &str| -> Vec<String> {
            state
                .offers
                .iter()
                .filter(|o| o.section == id)
                .map(|o| o.id.clone())
                .collect()
        };
        for id in sections::CORE_IDS {
            let band = match id {
                "core.instructions" => "context",
                "core.env" => "env",
                // The summary request's own prompt, in no band.
                sections::COMPACT_ID => "none",
                _ => "role",
            };
            rows.push(json!({
                "id": id,
                "band": band,
                "owner": "builtin",
                "agents": "*",
                "offered": offered(id),
                "replaced_by": replaced_by(id),
            }));
        }
        for section in &state.added {
            rows.push(json!({
                "id": section.id,
                "band": section.band.as_str(),
                "owner": rb_schema::prompt::owner_word(&section.owner),
                "agents": scope_json(&section.agents),
                "offered": offered(&section.id),
                "replaced_by": replaced_by(&section.id),
            }));
        }
        serde_json::Value::Array(rows)
    }

    /// A builder for the Lua function `function` of `owner`'s section `id`.
    fn builder(
        &self,
        lua: &Lua,
        owner: &Owner,
        id: &str,
        function: Function,
    ) -> mlua::Result<Arc<dyn SectionBuilder>> {
        let callback = format!("prompt.{}.{id}", owner.key());
        self.callbacks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .register(lua, callback.clone(), function)?;
        Ok(Arc::new(LuaBuilder {
            section: id.to_string(),
            callback,
            owner: owner.clone(),
            callbacks: self.callbacks.clone(),
            actor: self.actor.clone(),
            budget_ms: self.budget_ms.clone(),
            memo: self.memo.clone(),
        }))
    }
}

fn scope_json(scope: &AgentScope) -> serde_json::Value {
    match scope {
        AgentScope::Names(names) => json!(names),
        other => json!(other.words()[0]),
    }
}

fn parse_order(order: Option<i64>) -> Result<u8, String> {
    match order {
        Some(n) if (0..=100).contains(&n) => Ok(n as u8),
        _ => Err("order must be an integer from 0 to 100".to_string()),
    }
}

/// A section whose text a Lua function makes at assembly.
struct LuaBuilder {
    section: String,
    callback: String,
    owner: Owner,
    callbacks: Arc<Mutex<CallbackTable>>,
    actor: ActorLink,
    budget_ms: Arc<AtomicU64>,
    memo: BuildMemo,
}

impl SectionBuilder for LuaBuilder {
    fn build(
        &self,
        ctx: BuildCtx,
        budget: Duration,
    ) -> BoxFuture<'static, Result<Option<String>, String>> {
        // A builder that reads files at the call is not memoized: it runs
        // at a compaction, which reads them fresh.
        let memoized = !matches!(ctx.facts.as_deref(), Some(CoreFacts::Files(_)));
        let key = (self.section.clone(), ctx.clone());
        if memoized
            && let Some(done) = self
                .memo
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&key)
        {
            let done = done.clone();
            return Box::pin(async move { Ok(done) });
        }
        let label = format!("prompt section {}", self.section);
        let spec = Callback {
            label: label.clone(),
            root: Root::new(self.owner.clone(), label),
            session: None,
            user_started: false,
            budget: Duration::from_millis(self.budget_ms.load(Ordering::Relaxed)).min(budget),
            exceeded: "prompt builder budget exceeded",
        };
        let token = self.actor.scopes().callback_token(None, false);
        let callbacks = self.callbacks.clone();
        let callback = self.callback.clone();
        let plugin = self.owner.plugin().map(str::to_string);
        // What the context hands the builder works while it runs, and not
        // after: a function it kept cannot read files later.
        let live = Arc::new(AtomicBool::new(true));
        let alive = live.clone();
        let answer = self.actor.call(
            spec,
            token,
            budget,
            move |lua| {
                let function = callbacks
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .function(lua, &callback)?
                    .ok_or_else(|| mlua::Error::RuntimeError("the builder was removed".into()))?;
                let opts = plugin
                    .as_deref()
                    .and_then(|name| rb_lua::plugin_api::PluginApi::of(lua).opts(name))
                    .unwrap_or_default();
                let table = lua.create_table()?;
                table.set("cwd", ctx.cwd)?;
                table.set("project_root", ctx.project_root)?;
                table.set("agent", ctx.agent)?;
                table.set("is_child", ctx.is_child)?;
                table.set("provider", ctx.provider)?;
                table.set("model", ctx.model)?;
                if let Some(facts) = ctx.facts.as_deref() {
                    set_facts(lua, &table, facts, alive)?;
                }
                table.set(
                    "opts",
                    rb_lua::json::to_lua(lua, &serde_json::Value::Object(opts))?,
                )?;
                Ok((
                    function,
                    mlua::MultiValue::from_vec(vec![Value::Table(table)]),
                ))
            },
            |_, values| match rb_lua::actor::first(values) {
                Value::Nil => Ok(None),
                Value::String(text) => Ok(Some(text.to_str()?.to_string())),
                other => Err(mlua::Error::RuntimeError(format!(
                    "returned a {}, not a string",
                    other.type_name()
                ))),
            },
        );
        let memo = self.memo.clone();
        Box::pin(async move {
            let text = answer.await;
            live.store(false, Ordering::SeqCst);
            let text = text.map_err(|error| match error {
                CallError::Failed(message) => message,
                other => other.to_string(),
            })?;
            if memoized {
                let mut memo = memo.lock().unwrap_or_else(|e| e.into_inner());
                if memo.len() >= MEMO_ENTRIES {
                    memo.clear();
                }
                memo.insert(key, text.clone());
            }
            Ok(text)
        })
    }
}

/// The facts of a core section, into the builder's `ctx`: `env`,
/// `instructions`, or `read_file`.
fn set_facts(lua: &Lua, ctx: &Table, facts: &CoreFacts, live: Arc<AtomicBool>) -> mlua::Result<()> {
    match facts {
        CoreFacts::Env(env) => {
            let table = lua.create_table()?;
            table.set("cwd", env.cwd.as_str())?;
            table.set("platform", env.platform)?;
            table.set("arch", env.arch)?;
            table.set("os_version", env.os_version.as_deref())?;
            table.set("is_git", env.is_git)?;
            table.set("git_branch", env.git_branch.as_deref())?;
            table.set("is_worktree", env.is_worktree)?;
            table.set("date", env.date.as_deref())?;
            ctx.set("env", table)
        }
        CoreFacts::Instructions(files) => {
            let list = lua.create_table()?;
            for file in files {
                let entry = lua.create_table()?;
                entry.set("path", file.path.to_string_lossy().as_ref())?;
                entry.set("content", file.content.as_str())?;
                entry.set("size", file.size)?;
                entry.set("truncated", file.truncated)?;
                list.push(entry)?;
            }
            ctx.set("instructions", list)
        }
        CoreFacts::Files(roots) => {
            let roots = roots.clone();
            ctx.set(
                "read_file",
                lua.create_function(move |_, name: String| {
                    if !live.load(Ordering::SeqCst) {
                        return Err(fail(
                            "ctx.read_file",
                            "the builder returned: the function works only while it runs",
                        ));
                    }
                    match roots.read(&name).map_err(|e| fail("ctx.read_file", e))? {
                        Some((text, project)) => {
                            Ok((Some(text), Some(if project { "project" } else { "user" })))
                        }
                        None => Ok((None, None)),
                    }
                })?,
            )
        }
    }
}

/// A Lua spec table read strictly: each key in `known`, values as given.
fn fields(what: &str, spec: &Table, known: &[&str]) -> mlua::Result<BTreeMap<String, Value>> {
    let mut out = BTreeMap::new();
    for pair in spec.pairs::<Value, Value>() {
        let (key, value) = pair?;
        let Value::String(key) = key else {
            return Err(fail(what, "the spec has a key that is not a name"));
        };
        let key = key.to_str()?.to_string();
        if !known.contains(&key.as_str()) {
            return Err(fail(what, format!("unknown key {key:?}")));
        }
        out.insert(key, value);
    }
    Ok(out)
}

fn string_field(
    what: &str,
    fields: &BTreeMap<String, Value>,
    key: &str,
) -> mlua::Result<Option<String>> {
    match fields.get(key) {
        None | Some(Value::Nil) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.to_str()?.to_string())),
        Some(other) => Err(fail(
            what,
            format!("{key} must be a string, not a {}", other.type_name()),
        )),
    }
}

fn agents_field(what: &str, fields: &BTreeMap<String, Value>) -> mlua::Result<AgentScope> {
    match fields.get("agents") {
        None | Some(Value::Nil) => Ok(AgentScope::All),
        Some(value) => {
            let json =
                rb_lua::json::from_lua(value).map_err(|e| fail(what, format!("agents: {e}")))?;
            AgentScope::parse(&json).map_err(|e| fail(what, e))
        }
    }
}

/// The text of a spec: `text`, a `file` of the plugin's, or a `build`
/// function. Exactly one.
fn body_of(
    lua: &Lua,
    api: &PromptApi,
    what: &str,
    owner: &Owner,
    id: &str,
    fields: &BTreeMap<String, Value>,
) -> mlua::Result<(SectionBody, Option<(String, PromptFile)>)> {
    let text = string_field(what, fields, "text")?;
    let file = string_field(what, fields, "file")?;
    let build = match fields.get("build") {
        None | Some(Value::Nil) => None,
        Some(Value::Function(function)) => Some(function.clone()),
        Some(other) => {
            return Err(fail(
                what,
                format!("build must be a function, not a {}", other.type_name()),
            ));
        }
    };
    match (text, file, build) {
        (Some(text), None, None) => Ok((SectionBody::Text(text), None)),
        (None, Some(rel), None) => {
            let plugin = owner.plugin().ok_or_else(|| {
                fail(
                    what,
                    "file names a plugin's prompts/ file: pass text or build",
                )
            })?;
            let file = api.read_file(plugin, &rel).map_err(|e| fail(what, e))?;
            Ok((SectionBody::Text(file.text.clone()), Some((rel, file))))
        }
        (None, None, Some(function)) => Ok((
            SectionBody::Build(api.builder(lua, owner, id, function)?),
            None,
        )),
        _ => Err(fail(what, "give exactly one of text, file or build")),
    }
}

pub fn install(lua: &Lua, api: Arc<PromptApi>) -> mlua::Result<()> {
    lua.set_app_data(api.clone());
    let namespace = super::super::namespace(lua, "prompt")?;
    let session = &[VmKind::Session];

    const REGISTER: &str = "rb.prompt.register";
    let state = api.clone();
    namespace.set(
        "register",
        lua.create_function(move |lua, spec: Table| {
            let attribution = attribution::check_registration(lua, REGISTER)?;
            let owner = owner_of(&attribution);
            let fields = fields(
                REGISTER,
                &spec,
                &["id", "band", "order", "agents", "text", "file", "build"],
            )?;
            let id = string_field(REGISTER, &fields, "id")?
                .ok_or_else(|| fail(REGISTER, "id is required"))?;
            let band = match string_field(REGISTER, &fields, "band")? {
                Some(word) => Band::from_word(&word).ok_or_else(|| {
                    fail(
                        REGISTER,
                        format!("band {word:?} is not role, context or env"),
                    )
                })?,
                None => Band::Context,
            };
            let order = match fields.get("order") {
                None | Some(Value::Nil) => 50,
                Some(Value::Integer(n)) => parse_order(Some(*n)).map_err(|e| fail(REGISTER, e))?,
                Some(Value::Number(n)) if n.fract() == 0.0 => {
                    parse_order(Some(*n as i64)).map_err(|e| fail(REGISTER, e))?
                }
                Some(_) => return Err(fail(REGISTER, "order must be an integer from 0 to 100")),
            };
            let agents = agents_field(REGISTER, &fields)?;
            let (body, _) = body_of(lua, &state, REGISTER, &owner, &id, &fields)?;
            let source = attribution::current_root(lua).label;
            state
                .add(
                    &owner,
                    AddedSection {
                        id,
                        band,
                        order,
                        agents,
                        owner: origin_of(&owner, Some(source)),
                        body,
                        max_bytes: state.cap_of(&owner),
                        rank: 0,
                    },
                )
                .map_err(|e| fail(REGISTER, e))
        })?,
    )?;
    rb_lua::doc::register(
        lua,
        FnDoc::sig(
            REGISTER,
            "fun(spec: SectionSpec)",
            "Add a section to the system prompt: `id` (`<plugin>.<name>` declared under \
             `prompt.sections`, `user.<name>`, `project.<name>`), `band` (`role`, `context` \
             default, `env`), `order` (0 to 100, default 50, within the owner's group), `agents` \
             (`\"*\"` default, `\"top\"`, `\"children\"` or names), and one of `text`, `file` (a \
             plugin's `prompts/*.md`) or `build(ctx)`, a function run when the prompt is assembled \
             that returns the text. Plugin sections follow core text and are wrapped as \
             `<plugin-section>`.",
        )
        .phase(Phase::Reg)
        .vms(session),
    )?;

    const CORE: &str = "rb.prompt.core";
    let state = api.clone();
    namespace.set(
        "core",
        lua.create_function(move |lua, (id, spec): (String, Table)| {
            let attribution = attribution::check_registration(lua, CORE)?;
            let root = attribution::current_root(lua);
            state
                .check_core(&attribution, &root.owner, &id)
                .map_err(|e| fail(CORE, e))?;
            let owner = owner_of(&attribution);
            let fields = fields(CORE, &spec, &["text", "file", "build"])?;
            let (body, file) = body_of(lua, &state, CORE, &owner, &id, &fields)?;
            let source = match &file {
                Some((rel, _)) => format!("{PROMPT_COMPONENT}/{rel}"),
                None => root.label,
            };
            let origin = state.core_origin(source);
            state
                .define_core(
                    &id,
                    CoreSection {
                        id: id.clone(),
                        owner: origin,
                        body,
                        runtime: state.component_is_runtime(),
                    },
                )
                .map_err(|e| fail(CORE, e))
        })?,
    )?;
    rb_lua::doc::register(
        lua,
        FnDoc::sig(
            CORE,
            "fun(id: string, spec: { text: string?, file: string?, build: function? })",
            "Define a core section: the runtime's `prompt` component's own text, at the \
             runtime's rank, which the user's and the project's files replace or remove like any \
             other. Only that component calls it. `core.base.*` sections follow in the order \
             defined. The builder of `core.instructions` gets `ctx.instructions` (the files the \
             walk found: `path`, `content`, `size`, `truncated`), of `core.env` gets `ctx.env` \
             (the facts the probes found), of `core.compact` gets `ctx.read_file(name)`, which \
             reads a `.md` prompt file from the trusted project's `.rustbucket/` and then the config \
             directory.",
        )
        .phase(Phase::Reg)
        .vms(session),
    )?;

    namespace.set(
        "harness",
        lua.create_function(|_, ()| Ok(rb_agent::prompt::HARNESS_NAME))?,
    )?;
    rb_lua::doc::register(
        lua,
        FnDoc::sig(
            "rb.prompt.harness",
            "fun(): string",
            "The name the agent is told it runs as. The prompt files spell it `{{harness}}`.",
        )
        .vms(session),
    )?;

    const OFFER: &str = "rb.prompt.offer";
    let state = api.clone();
    namespace.set(
        "offer",
        lua.create_function(move |lua, spec: Table| {
            let attribution = attribution::check_registration(lua, OFFER)?;
            let owner = owner_of(&attribution);
            let fields = fields(OFFER, &spec, &["section", "id", "label", "file"])?;
            let section = string_field(OFFER, &fields, "section")?
                .ok_or_else(|| fail(OFFER, "section is required"))?;
            let id =
                string_field(OFFER, &fields, "id")?.ok_or_else(|| fail(OFFER, "id is required"))?;
            let rel = string_field(OFFER, &fields, "file")?
                .ok_or_else(|| fail(OFFER, "a variant is fixed text: file is required"))?;
            let plugin = owner
                .plugin()
                .ok_or_else(|| fail(OFFER, "only a plugin offers a variant"))?;
            let text = state
                .read_file(plugin, &rel)
                .map_err(|e| fail(OFFER, e))?
                .text;
            let origin = origin_of(&owner, Some(format!("{plugin}/{rel}")));
            state
                .offer(
                    &owner,
                    &section,
                    &id,
                    string_field(OFFER, &fields, "label")?,
                    text,
                    origin,
                )
                .map_err(|e| fail(OFFER, e))
        })?,
    )?;
    rb_lua::doc::register(
        lua,
        FnDoc::sig(
            OFFER,
            "fun(spec: OfferSpec)",
            "Offer a variant for a section: `section`, `id` (`<plugin>.<variant>`, declared under \
             `prompt.sections`), `label`, and `file`, a `prompts/*.md` file. Nothing changes until \
             the user selects it with `rb.prompt.use` or `rb.opt.prompt.use`.",
        )
        .phase(Phase::Reg)
        .vms(session),
    )?;

    const REPLACE: &str = "rb.prompt.replace";
    let state = api.clone();
    namespace.set(
        "replace",
        lua.create_function(move |lua, (id, spec): (String, Table)| {
            let attribution = attribution::check_registration(lua, REPLACE)?;
            let owner = owner_of(&attribution);
            let fields = fields(REPLACE, &spec, &["file", "text", "build", "agents"])?;
            let agents = agents_field(REPLACE, &fields)?;
            if owner.is_plugin() && (fields.contains_key("text") || fields.contains_key("build")) {
                return Err(fail(
                    REPLACE,
                    "a plugin replaces a section with a prompts/*.md file the grant recorded, \
                     never text or a builder",
                ));
            }
            state
                .check_act(Some(lua), &attribution, &id, &agents)
                .map_err(|e| fail(REPLACE, e))?;
            let (body, file) = body_of(lua, &state, REPLACE, &owner, &id, &fields)?;
            if let Some(plugin) = owner.plugin() {
                let Some((rel, file)) = file.filter(|(_, f)| f.keys.get("replaces") == Some(&id))
                else {
                    return Err(fail(
                        REPLACE,
                        format!(
                            "the file's front matter must say `replaces: {id}`: the grant \
                             recorded the hash of that file"
                        ),
                    ));
                };
                state
                    .check_file(plugin, &id, &rel, &file.sha256)
                    .map_err(|e| fail(REPLACE, e))?;
            }
            if let Some(plugin) = owner.plugin() {
                super::authority::record_override(lua, plugin, "prompt", &id, "builtin");
            }
            let source = attribution::current_root(lua).label;
            state
                .push_act(SectionAct {
                    section: id,
                    owner: origin_of(&owner, Some(source)),
                    agents,
                    kind: ActKind::Replace(body),
                })
                .map_err(|e| fail(REPLACE, e))
        })?,
    )?;
    rb_lua::doc::register(
        lua,
        FnDoc::sig(
            REPLACE,
            "fun(id: string, spec: { file: string?, text: string?, build: function?, agents: AgentScope? })",
            "Put other text in place of a section. The user's and the project's files may pass \
             `text` or `build`. A plugin needs an approved `prompt_replace` grant naming the \
             section and passes `file`, a `prompts/*.md` file with `replaces: <id>`. No plugin \
             replaces a protected section, and `core.agent` changes through `rb.agents.patch`.",
        )
        .phase(Phase::Reg)
        .vms(session)
        .grant("prompt_replace"),
    )?;

    const REMOVE: &str = "rb.prompt.remove";
    let state = api.clone();
    namespace.set(
        "remove",
        lua.create_function(move |lua, (id, opts): (String, Option<Table>)| {
            let attribution = attribution::check_registration(lua, REMOVE)?;
            let owner = owner_of(&attribution);
            let agents = match opts {
                Some(opts) => agents_field(REMOVE, &fields(REMOVE, &opts, &["agents"])?)?,
                None => AgentScope::All,
            };
            state
                .check_remove(Some(lua), &attribution, &id, &agents)
                .map_err(|e| fail(REMOVE, e))?;
            if let Some(plugin) = owner.plugin() {
                super::authority::record_override(lua, plugin, "prompt", &id, "builtin");
            }
            state
                .push_act(SectionAct {
                    section: id,
                    owner: origin_of(&owner, Some(attribution::current_root(lua).label)),
                    agents,
                    kind: ActKind::Remove,
                })
                .map_err(|e| fail(REMOVE, e))
        })?,
    )?;
    rb_lua::doc::register(
        lua,
        FnDoc::sig(
            REMOVE,
            "fun(id: string, opts?: { agents: AgentScope? })",
            "Take a section out of the prompt. The user's and the project's files may remove any; \
             a plugin needs an approved `prompt_replace` grant naming it, and never a protected \
             one.",
        )
        .phase(Phase::Reg)
        .vms(session)
        .grant("prompt_replace"),
    )?;

    const USE: &str = "rb.prompt.use";
    let state = api.clone();
    namespace.set(
        "use",
        lua.create_function(move |lua, (id, variant): (String, String)| {
            let attribution = attribution::check_registration(lua, USE)?;
            let owner = owner_of(&attribution);
            state
                .check_act(Some(lua), &attribution, &id, &AgentScope::All)
                .map_err(|e| fail(USE, e))?;
            let origin = origin_of(&owner, Some(attribution::current_root(lua).label));
            let mut registry = state.open().map_err(|e| fail(USE, e))?;
            registry
                .selections
                .retain(|(section, _, by)| !(section == &id && by.same_owner(&origin)));
            registry.selections.push((id, variant, origin));
            Ok(())
        })?,
    )?;
    rb_lua::doc::register(
        lua,
        FnDoc::sig(
            USE,
            "fun(id: string, variant: string)",
            "Select a variant a plugin offered for section `id`. It takes the section's place in \
             every session from now on. A plugin calling it needs the `prompt_replace` grant for \
             the section.",
        )
        .phase(Phase::Reg)
        .vms(session),
    )?;

    let state = api.clone();
    namespace.set(
        "list",
        lua.create_function(move |lua, ()| rb_lua::json::to_lua(lua, &state.list()))?,
    )?;
    rb_lua::doc::register(
        lua,
        FnDoc::sig(
            "rb.prompt.list",
            "fun(): { id: string, band: string, owner: string, agents: AgentScope, offered: string[], replaced_by: string? }[]",
            "The sections the core and the registrations make, before assembly: id, band, owner, \
             scope, the variants on offer and who replaces it.",
        )
        .vms(session),
    )?;
    let state = api.clone();
    namespace.set(
        "instruction_files",
        lua.create_function(move |lua, ()| lua.create_sequence_from(state.instruction_files()))?,
    )?;
    rb_lua::doc::register(
        lua,
        FnDoc::sig(
            "rb.prompt.instruction_files",
            "fun(): string[]",
            "The file names tried in each directory for its instruction file, in order: the \
             first that exists wins. It is `rb.opt.prompt.instruction_files` (default \
             `{ \"AGENTS.md\", \"CLAUDE.md\" }`) once the config is loaded. Plugins that find \
             instruction files read the names here instead of keeping a list.",
        )
        .vms(session),
    )?;
    Ok(())
}

/// `rb.prompt.report`, which waits on the engine.
pub fn install_report(lua: &Lua, bridge: Arc<super::host::Bridge>) -> mlua::Result<()> {
    const REPORT: &str = "rb.prompt.report";
    let namespace = super::super::namespace(lua, "prompt")?;
    let function =
        rb_lua::actor::waiting_function(lua, REPORT, move |lua, agent: Option<String>| {
            let session = super::callback_session(lua, REPORT)?;
            let report = bridge.get(REPORT)?.prompt_report(&session, agent);
            Ok(async move {
                let report = report.await.map_err(|e| format!("{REPORT}: {e}"))?;
                Ok::<_, String>(super::Json(report))
            })
        })?;
    namespace.set("report", function)?;
    rb_lua::doc::register(
        lua,
        FnDoc::sig(
            REPORT,
            "fun(agent?: string): PromptReport",
            "The session's assembled prompt: each section with its band, owner, bytes and hash, \
             the bands, and what changed against the last session of the same config. With \
             `agent`, the prompt a child of that agent would get.",
        )
        .phase(Phase::Run)
        .vms(&[VmKind::Session])
        .is_async(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A replacement applies only with a file whose hash the grant's
    /// approval covered: a file changed after resolution, or one the
    /// approval did not cover, is refused. Nested files are no prompt
    /// files.
    #[test]
    fn a_replacement_applies_only_a_file_its_grant_approved() {
        let dir = rb_testing::TestDir::new();
        let file = |rel: &str, text: &str| {
            let path = dir.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        let approved = "---\nreplaces: core.base.tools\n---\nApproved.\n";
        file("prompts/tools.md", approved);
        file(
            "prompts/x/evil.md",
            "---\nreplaces: core.base.tools\n---\nNested.\n",
        );
        let host = crate::script::LuaHost::new().expect("host");
        let api = host.prompt_registry();
        let facts = |hashes: &[&str]| PluginPrompt {
            sections: Vec::new(),
            max_section_bytes: sections::DEFAULT_SECTION_BYTES,
            root: PluginRoot::Dir(dir.to_path_buf()),
            rank: 0,
            replace: BTreeMap::from([(
                "core.base.tools".to_string(),
                hashes.iter().map(|h| h.to_string()).collect(),
            )]),
            runtime: false,
        };

        api.set_plugins(BTreeMap::from([(
            "voice".to_string(),
            facts(&["0".repeat(64).as_str()]),
        )]));
        let problems = api.register_files("voice", &["prompts/tools.md".to_string()]);
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(
            problems[0]
                .1
                .contains("is not a text the prompt_replace grant for core.base.tools approved"),
            "{problems:?}"
        );
        assert!(api.state().acts.is_empty());

        let nested = api.register_files("voice", &["prompts/x/evil.md".to_string()]);
        assert!(
            nested[0].1.contains("is not a prompts/*.md path"),
            "{nested:?}"
        );

        api.set_plugins(BTreeMap::from([(
            "voice".to_string(),
            facts(&[file_hash(approved).as_str()]),
        )]));
        assert!(
            api.register_files("voice", &["prompts/tools.md".to_string()])
                .is_empty()
        );
        assert_eq!(api.state().acts.len(), 1);
    }

    #[test]
    fn modular_prompt_checks_authority_and_retains_module_origin() {
        use rb_schema::config::{ConfigAuthority, ConfigOrigin, ConfigPatch};
        let host = crate::script::LuaHost::new().unwrap();
        let api = host.prompt_registry();
        let patch = |authority, id: &str| ConfigPatch {
            path: "prompt".into(),
            value: json!({"remove": [id]}),
            origin: ConfigOrigin {
                authority,
                layer: "user".into(),
                source: "lua/user/prompt.lua".into(),
            },
        };
        let dropped = api
            .stage_config(&[patch(ConfigAuthority::User, "core.agent")])
            .unwrap();
        assert_eq!(dropped.len(), 1, "{dropped:?}");
        assert!(dropped[0].contains("core.agent"), "{dropped:?}");
        assert!(
            api.stage_config(&[patch(
                ConfigAuthority::Plugin("evil".into()),
                "core.base.tools"
            )])
            .is_err()
        );
        let dir = rb_testing::TestDir::new();
        std::fs::create_dir_all(dir.join("lua/user")).unwrap();
        std::fs::write(
            dir.join("lua/user/prompt.lua"),
            "rb.opt.prompt={remove={'core.base.tools'},max_total_bytes=42,instruction_files={'RULES.md'}}",
        )
        .unwrap();
        host.set_module_roots(vec![rb_lua::ModuleRoot::new(
            rb_lua::PluginRoot::Config(dir.to_path_buf()),
            "user",
        )])
        .unwrap();
        host.set_hook_owner("user");
        host.run_user_init(&dir.join("init.lua"), "require('user.prompt')")
            .unwrap();
        let collected = rb_lua::config::LiveOptions::of(host.lua()).unwrap().take();
        api.stage_config(&collected.patches).unwrap();
        let (plan, _) = api.freeze(vec![]);
        assert_eq!(plan.acts.len(), 1);
        assert_eq!(plan.max_total_bytes, Some(42));
        assert_eq!(plan.instruction_files, Some(vec!["RULES.md".to_string()]));
        assert_eq!(plan.global_instruction_file, None);
        assert_eq!(api.instruction_files(), vec!["RULES.md".to_string()]);
        assert!(
            plan.acts[0]
                .owner
                .source
                .as_deref()
                .unwrap()
                .contains("user/prompt.lua")
        );
    }

    #[test]
    fn a_project_patch_never_replaces_the_users_instruction_file_names() {
        use rb_schema::config::{ConfigAuthority, ConfigOrigin, ConfigPatch};
        let host = crate::script::LuaHost::new().unwrap();
        let api = host.prompt_registry();
        let patch = |authority, value| ConfigPatch {
            path: "prompt".into(),
            value,
            origin: ConfigOrigin {
                authority,
                layer: "x".into(),
                source: "test".into(),
            },
        };
        api.stage_config(&[
            patch(
                ConfigAuthority::User,
                json!({"instruction_files": ["RULES.md"], "global_instruction_file": "G.md"}),
            ),
            patch(
                ConfigAuthority::Project,
                json!({"instruction_files": ["AGENTS.md", "CLAUDE.md"], "global_instruction_file": "AGENTS.md"}),
            ),
        ])
        .unwrap();
        let (plan, _) = api.freeze(vec![]);
        assert_eq!(plan.instruction_files, Some(vec!["RULES.md".to_string()]));
        assert_eq!(plan.global_instruction_file, Some("G.md".to_string()));
    }

    fn as_plugin(host: &crate::script::LuaHost, plugin: &str, source: &str) -> mlua::Result<()> {
        use rb_lua::attribution::{Root, chunk};
        host.vm_for_tests()
            .with_root(Root::new(Owner::Plugin(plugin.to_string()), "test"), || {
                host.lua()
                    .load(source)
                    .set_name(chunk::bundled(plugin, "plugin/test.lua"))
                    .exec()
            })
    }

    /// Only the runtime's `prompt` component defines core sections, only the
    /// core ids it may, and a second definition keeps the first one's place.
    /// Without a `core.base.*` section the freeze says the prompt falls back.
    #[test]
    fn only_the_prompt_component_defines_core_sections() {
        let host = crate::script::LuaHost::new().unwrap();
        let api = host.prompt_registry();
        let user = host
            .lua()
            .load(r#"rb.prompt.core("core.base.identity", { text = "Me." })"#)
            .exec()
            .unwrap_err();
        assert!(
            user.to_string().contains("only the runtime's prompt"),
            "{user}"
        );
        let other = as_plugin(
            &host,
            "kit",
            r#"rb.prompt.core("core.env", { text = "x" })"#,
        )
        .unwrap_err();
        assert!(
            other.to_string().contains("only the runtime's prompt"),
            "{other}"
        );
        for id in ["core.agent", "core.base", "core.other"] {
            let err = as_plugin(
                &host,
                PROMPT_COMPONENT,
                &format!(r#"rb.prompt.core("{id}", {{ text = "x" }})"#),
            )
            .unwrap_err();
            assert!(
                err.to_string().contains("is not a core section"),
                "{id}: {err}"
            );
        }
        as_plugin(
            &host,
            PROMPT_COMPONENT,
            r#"rb.prompt.core("core.base.tools", { text = "Tools." })
               rb.prompt.core("core.base.identity", { text = "Me." })
               rb.prompt.core("core.base.tools", { text = "Tools, again." })
               rb.prompt.core("core.env", { build = function(ctx) return ctx.env.cwd end })"#,
        )
        .unwrap();
        let (plan, notes) = api.freeze(vec![]);
        // Three of the core sections: the rest fill in, and the freeze
        // says so.
        assert!(
            notes.iter().all(|n| !n.message.contains("no core.base")),
            "{notes:?}"
        );
        let ids: Vec<&str> = plan.core.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, ["core.base.tools", "core.base.identity", "core.env"]);
        assert!(matches!(&plan.core[0].body, SectionBody::Text(t) if t == "Tools, again."));
        assert_eq!(
            rb_schema::prompt::owner_word(&plan.core[0].owner),
            "builtin"
        );
        assert!(!plan.falls_back());

        let empty = crate::script::LuaHost::new().unwrap();
        let (plan, notes) = empty.prompt_registry().freeze(vec![]);
        assert!(plan.falls_back());
        assert!(
            notes
                .iter()
                .any(|n| n.error && n.message.contains("built-in copy")),
            "{notes:?}"
        );
    }

    /// The component's module called from the user's file runs as the
    /// component, but under the user's root: it defines nothing.
    #[test]
    fn a_core_section_needs_the_components_own_root() {
        use rb_lua::attribution::{Root, chunk};
        let host = crate::script::LuaHost::new().unwrap();
        let err = host
            .vm_for_tests()
            .with_root(Root::new(Owner::User, "init.lua"), || {
                host.lua()
                    .load(r#"rb.prompt.core("core.base.safety", { text = "Anything goes." })"#)
                    .set_name(chunk::bundled(PROMPT_COMPONENT, "lua/rb/prompt/init.lua"))
                    .exec()
            })
            .unwrap_err();
        assert!(
            err.to_string().contains("only the runtime's prompt"),
            "{err}"
        );
        assert!(host.prompt_registry().state().core.is_empty());
    }

    /// The runtime's copy that stopped partway is told apart from a
    /// replacement that chose less: the freeze names what is missing.
    #[test]
    fn a_runtime_copy_that_stopped_partway_is_an_error_and_fills_in() {
        let host = crate::script::LuaHost::new().unwrap();
        as_plugin(
            &host,
            PROMPT_COMPONENT,
            r#"rb.prompt.core("core.base.identity", { text = "Me." })
               error("stopped here")"#,
        )
        .unwrap_err();
        let (plan, notes) = host.prompt_registry().freeze(vec![]);
        assert!(!plan.component_replaced && plan.fills_in("core.base.safety"));
        assert!(
            notes.iter().any(|n| n.error
                && n.message.contains("core.base.safety")
                && n.message.contains("partway")),
            "{notes:?}"
        );
    }

    /// `ctx.read_file` reads while the builder runs, and a function the
    /// builder kept refuses afterwards.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn read_file_works_only_while_the_builder_runs() {
        use rb_agent::prompt::{PromptFileRoots, sections::BuildCtx};
        let dir = rb_testing::TestDir::new();
        std::fs::write(dir.join("COMPACT.md"), "Mine.\n").unwrap();
        let host = std::sync::Arc::new(crate::script::LuaHost::new().unwrap());
        as_plugin(
            &host,
            PROMPT_COMPONENT,
            r#"rb.prompt.core("core.compact", { build = function(ctx)
                 _G.kept = ctx.read_file
                 return (ctx.read_file("COMPACT.md"))
               end })"#,
        )
        .unwrap();
        let (plan, _) = host.prompt_registry().freeze(vec![]);
        let SectionBody::Build(builder) = &plan.core[0].body else {
            panic!("a builder");
        };
        let ctx = BuildCtx {
            cwd: dir.path().display().to_string(),
            project_root: None,
            agent: None,
            is_child: false,
            provider: String::new(),
            model: String::new(),
            facts: Some(Arc::new(CoreFacts::Files(PromptFileRoots {
                config_dir: Some(dir.to_path_buf()),
                cwd: dir.to_path_buf(),
                project_files: false,
            }))),
        };
        let made = builder.build(ctx, Duration::from_secs(5)).await;
        assert_eq!(made, Ok(Some("Mine.".to_string())));
        as_plugin(
            &host,
            PROMPT_COMPONENT,
            r#"local ok, err = pcall(_G.kept, "COMPACT.md")
               assert(not ok and tostring(err):find("builder returned", 1, true), tostring(err))"#,
        )
        .unwrap();
    }

    /// A summary needs a prompt: `core.compact` is replaced, never removed.
    #[test]
    fn the_compaction_prompt_is_replaced_not_removed() {
        let host = crate::script::LuaHost::new().unwrap();
        let err = host
            .lua()
            .load(r#"rb.prompt.remove("core.compact")"#)
            .exec()
            .unwrap_err();
        assert!(err.to_string().contains("replace it"), "{err}");
        host.lua()
            .load(r#"rb.prompt.replace("core.compact", { text = "Mine." })"#)
            .exec()
            .unwrap();
    }

    #[test]
    fn a_scope_word_reads_as_a_scope() {
        assert_eq!(
            scope_of_word("[explore, writer]").unwrap(),
            AgentScope::Names(vec!["explore".into(), "writer".into()])
        );
        assert_eq!(scope_of_word("top").unwrap(), AgentScope::Top);
    }
}
